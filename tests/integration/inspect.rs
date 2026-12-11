use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use crate::common::is_root;
use crate::fixtures::{
    PermissionsGuard, clean_env, clean_env_minimal, commit_files, init_git_repo,
    init_tasks_repo_with, open_default, run_git,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::history::{
    HistoryRecordRequest, TOPIC_BLOB_CONFLICT_MARKER, TOPIC_BLOB_INVALID_UTF8,
    TOPIC_BLOB_TOPIC_HEADER, commit_info, history_paths_unsorted, history_record, history_records,
    scan_topic_blobs, tree_changes, tree_ticket_entries,
};
use tasks::inspect::{
    STATUS_IGNORED, STATUS_INDEX_MODIFIED, STATUS_INDEX_NEW, STATUS_WT_DELETED, STATUS_WT_MODIFIED,
    STATUS_WT_NEW, STATUS_WT_UNREADABLE, check_readable_directories, describe_changes,
    reference_exact, status_and_index_audit, tree_at, validate_literal_path,
};
use tasks::sparse_merge::{merge_clean_into_index, sparse_checkout_trees};
use tasks::store::TaskStore;
use tasks::transactions::{
    SignatureEnv, TreeEdit, edit_tree, validate_index_format_bytes, validate_index_format_file,
};
use tempfile::TempDir;

#[test]
fn inspect_validates_literal_path_readability_and_emits_wt_unreadable() {
    if is_root() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    fs::create_dir_all(repo_dir.join("deep/sub")).unwrap();
    fs::write(repo_dir.join("content.txt"), "hello\n").unwrap();
    fs::write(repo_dir.join("other.txt"), "other\n").unwrap();
    fs::write(repo_dir.join("deep/sub/one.txt"), "tracked\n").unwrap();
    run_git(
        &repo_dir,
        &["add", "content.txt", "other.txt", "deep/sub/one.txt"],
    );
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // 1. Unrelated unreadable directory must not break scoped literal_paths.
    let unrelated = repo_dir.join("storage/secret");
    fs::create_dir_all(&unrelated).unwrap();
    fs::write(unrelated.join("blob"), "hidden\n").unwrap();
    perms.set_mode(&unrelated, 0o000, 0o755);
    let (clean, _) = status_and_index_audit(&opened, true, Some(&["content.txt"])).unwrap();
    assert!(clean.is_empty(), "got unexpected changes: {clean:?}");

    // 2. Unreadable parent directory and mode-0444 parent of a requested literal path MUST fail.
    let hidden = repo_dir.join("hidden");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("precious"), "local\n").unwrap();
    perms.set_mode(&hidden, 0o000, 0o755);
    let err_parent =
        status_and_index_audit(&opened, false, Some(&["hidden/precious"])).unwrap_err();
    assert!(
        err_parent.contains("inspect worktree directories"),
        "got: {err_parent}"
    );
    let err_prefix = status_and_index_audit(&opened, true, Some(&["hidden"])).unwrap_err();
    assert!(
        err_prefix.contains("inspect worktree directories"),
        "got: {err_prefix}"
    );

    let noexec = repo_dir.join("noexec");
    fs::create_dir(&noexec).unwrap();
    fs::write(noexec.join("file.txt"), "data\n").unwrap();
    perms.set_mode(&noexec, 0o444, 0o755);
    let err_noexec = status_and_index_audit(&opened, true, Some(&["noexec/file.txt"])).unwrap_err();
    assert!(
        err_noexec.contains("inspect worktree directories"),
        "got: {err_noexec}"
    );
    let err_noexec_dir = status_and_index_audit(&opened, true, Some(&["noexec"])).unwrap_err();
    assert!(
        err_noexec_dir.contains("inspect worktree directories"),
        "got: {err_noexec_dir}"
    );
    perms.restore_now(&noexec);
    fs::remove_dir_all(&noexec).unwrap();

    // Symlinked directory pointing to an unreadable directory outside the worktree
    // must never be followed during scoped or full directory readability checks.
    let outside_locked = tmp.path().join("outside-locked");
    fs::create_dir(&outside_locked).unwrap();
    perms.set_mode(&outside_locked, 0o000, 0o755);
    let link_to_locked = repo_dir.join("link-to-locked");
    symlink(&outside_locked, &link_to_locked).unwrap();
    let (scoped_link_child, _) =
        status_and_index_audit(&opened, true, Some(&["link-to-locked/inside"])).unwrap();
    assert!(scoped_link_child.is_empty(), "got: {scoped_link_child:?}");
    let (scoped_link_self, _) =
        status_and_index_audit(&opened, true, Some(&["link-to-locked"])).unwrap();
    assert_eq!(scoped_link_self.len(), 1, "got: {scoped_link_self:?}");
    assert_eq!(scoped_link_self[0].path, "link-to-locked");
    fs::remove_file(&link_to_locked).unwrap();
    perms.restore_now(&outside_locked);
    fs::remove_dir(&outside_locked).unwrap();

    // 3. Ignored unreadable parent is skipped only when include_ignored=false & untracked.
    fs::create_dir_all(opened.common_dir.join("info")).unwrap();
    fs::write(opened.common_dir.join("info/exclude"), "hidden/\ndeep/\n").unwrap();
    let (ign_skip, _) = status_and_index_audit(&opened, false, Some(&["hidden/precious"])).unwrap();
    assert!(ign_skip.is_empty());
    let err_ign_inc =
        status_and_index_audit(&opened, true, Some(&["hidden/precious"])).unwrap_err();
    assert!(
        err_ign_inc.contains("inspect worktree directories"),
        "got: {err_ign_inc}"
    );
    perms.restore_now(&hidden);
    fs::remove_dir_all(&hidden).unwrap();

    // 4. Tracked nested unreadable directory under ignored ancestor MUST fail even when include_ignored=false!
    let deep_sub = repo_dir.join("deep/sub");
    perms.set_mode(&deep_sub, 0o000, 0o755);
    let err_deep_file =
        status_and_index_audit(&opened, false, Some(&["deep/sub/one.txt"])).unwrap_err();
    assert!(
        err_deep_file.contains("inspect worktree directories"),
        "got: {err_deep_file}"
    );
    let err_deep_dir = status_and_index_audit(&opened, false, Some(&["deep"])).unwrap_err();
    assert!(
        err_deep_dir.contains("inspect worktree directories"),
        "got: {err_deep_dir}"
    );
    perms.restore_now(&deep_sub);

    // Restore unrelated dir so we can also test full-worktree status with unreadable files.
    perms.restore_now(&unrelated);
    fs::remove_dir_all(repo_dir.join("storage")).unwrap();

    // 5. Unreadable tracked regular file emits STATUS_WT_UNREADABLE cleanly (both scoped & full)
    //    alongside other modified, staged, and unreadable untracked files!
    let content_path = repo_dir.join("content.txt");
    fs::write(&content_path, "world\n").unwrap(); // same size as "hello\n"
    run_git(&repo_dir, &["add", "content.txt"]); // staged modification too!
    perms.set_mode(&content_path, 0o000, 0o644);
    fs::write(repo_dir.join("other.txt"), "dirty-other\n").unwrap();
    let untracked_secret = repo_dir.join("untracked-secret.txt");
    fs::write(&untracked_secret, "nope\n").unwrap();
    perms.set_mode(&untracked_secret, 0o000, 0o644);

    let (scoped, _) = status_and_index_audit(&opened, false, Some(&["content.txt"])).unwrap();
    assert_eq!(scoped.len(), 1, "got: {scoped:?}");
    assert_eq!(scoped[0].path, "content.txt");
    assert_ne!(scoped[0].status & STATUS_WT_UNREADABLE, 0);
    assert_ne!(scoped[0].status & STATUS_INDEX_MODIFIED, 0);
    assert!(describe_changes(&scoped).contains("unreadable"));

    let (full, _) = status_and_index_audit(&opened, false, None).unwrap();
    let by_path: BTreeMap<_, _> = full.iter().map(|c| (c.path.as_str(), c.status)).collect();
    assert_ne!(by_path["content.txt"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(by_path["content.txt"] & STATUS_INDEX_MODIFIED, 0);
    assert_ne!(by_path["other.txt"] & STATUS_WT_MODIFIED, 0);
    assert_ne!(by_path["untracked-secret.txt"] & STATUS_WT_NEW, 0);
    assert_ne!(by_path["untracked-secret.txt"] & STATUS_WT_UNREADABLE, 0);

    // Cleanup permissions so TempDir removes cleanly.
    perms.restore_now(&content_path);
    perms.restore_now(&untracked_secret);
}

#[test]
fn status_and_index_audit_detects_unreadable_tracked_files_under_trustctime_false_and_preserves_scoped_boundaries()
 {
    if is_root() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    run_git(&repo_dir, &["config", "core.trustctime", "false"]);

    fs::create_dir_all(repo_dir.join("sub")).unwrap();
    fs::create_dir_all(repo_dir.join("sub-other")).unwrap();
    fs::write(repo_dir.join("root.txt"), "root\n").unwrap();
    fs::write(repo_dir.join("sub/a.txt"), "alpha\n").unwrap();
    fs::write(repo_dir.join("sub/b.txt"), "beta\n").unwrap();
    fs::write(repo_dir.join("sub-other/c.txt"), "gamma\n").unwrap();
    run_git(
        &repo_dir,
        &[
            "add",
            "root.txt",
            "sub/a.txt",
            "sub/b.txt",
            "sub-other/c.txt",
        ],
    );
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // Unreadable sibling directory outside literal_paths scope must remain untouched.
    let locked_sibling = repo_dir.join("unrelated/locked");
    fs::create_dir_all(&locked_sibling).unwrap();
    fs::write(locked_sibling.join("secret"), "x\n").unwrap();
    perms.set_mode(&locked_sibling, 0o000, 0o755);

    let (clean_scoped, _) =
        status_and_index_audit(&opened, true, Some(&["root.txt", "sub/a.txt"])).unwrap();
    assert!(
        clean_scoped.is_empty(),
        "expected clean scoped status, got: {clean_scoped:?}"
    );

    // chmod 000 on unmodified tracked files must emit STATUS_WT_UNREADABLE even when
    // core.trustctime=false (mtime/size/ino are unchanged!).
    let root_path = repo_dir.join("root.txt");
    let sub_a_path = repo_dir.join("sub/a.txt");
    let sub_b_path = repo_dir.join("sub/b.txt");
    perms.set_mode(&root_path, 0o000, 0o644);
    perms.set_mode(&sub_a_path, 0o000, 0o644);
    // Write-only (mode 0200): owner read bit cleared.
    perms.set_mode(&sub_b_path, 0o200, 0o644);

    // Scoped exact file lookup must not collapse root-level pathspecs to "" and fail on sibling dir.
    let (scoped_root, _) =
        status_and_index_audit(&opened, true, Some(&["root.txt", "nonexistent.txt"])).unwrap();
    assert_eq!(scoped_root.len(), 1, "got: {scoped_root:?}");
    assert_eq!(scoped_root[0].path, "root.txt");
    assert_ne!(scoped_root[0].status & STATUS_WT_UNREADABLE, 0);

    // Scoped directory prefix must find tracked files under `sub/` without touching `sub-other/` or sibling dir.
    let (scoped_dir, _) = status_and_index_audit(&opened, false, Some(&["sub"])).unwrap();
    let scoped_dir_map: BTreeMap<_, _> = scoped_dir
        .iter()
        .map(|c| (c.path.as_str(), c.status))
        .collect();
    assert_eq!(scoped_dir_map.len(), 2, "got: {scoped_dir:?}");
    assert_ne!(scoped_dir_map["sub/a.txt"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(scoped_dir_map["sub/b.txt"] & STATUS_WT_UNREADABLE, 0);

    // Overlapping and duplicate literal pathspecs must deduplicate cleanly.
    let (scoped_overlap, _) =
        status_and_index_audit(&opened, false, Some(&["sub", "sub/a.txt", "sub/a.txt"])).unwrap();
    assert_eq!(scoped_overlap, scoped_dir);

    // Sibling prefix (`sub-other/c.txt`) remains clean and does not collide with `sub`.
    let (scoped_other, _) =
        status_and_index_audit(&opened, false, Some(&["sub-other/c.txt"])).unwrap();
    assert!(
        scoped_other.is_empty(),
        "expected sub-other/c.txt clean, got: {scoped_other:?}"
    );

    // Restore & remove unrelated locked directory, then verify full worktree scan.
    perms.restore_now(&locked_sibling);
    fs::remove_dir_all(repo_dir.join("unrelated")).unwrap();

    let (full, _) = status_and_index_audit(&opened, false, None).unwrap();
    let full_map: BTreeMap<_, _> = full.iter().map(|c| (c.path.as_str(), c.status)).collect();
    assert_eq!(full_map.len(), 3, "got: {full:?}");
    assert_ne!(full_map["root.txt"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(full_map["sub/a.txt"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(full_map["sub/b.txt"] & STATUS_WT_UNREADABLE, 0);
    assert!(!full_map.contains_key("sub-other/c.txt"));

    // Cleanup permissions so TempDir removes cleanly.
    perms.restore_now(&root_path);
    perms.restore_now(&sub_a_path);
    perms.restore_now(&sub_b_path);
}

#[test]
fn status_and_index_audit_detects_unreadable_tracked_symlink_under_core_symlinks_false() {
    if is_root() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );

    fs::write(repo_dir.join("target.txt"), "hello\n").unwrap();
    symlink("target.txt", repo_dir.join("link_item")).unwrap();
    run_git(&repo_dir, &["add", "target.txt", "link_item"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    // Disable symlinks and re-checkout `link_item` so Git materializes the
    // tracked symlink as a regular file on disk while keeping `Mode::SYMLINK`
    // in the index.
    run_git(&repo_dir, &["config", "core.symlinks", "false"]);
    fs::remove_file(repo_dir.join("link_item")).unwrap();
    run_git(&repo_dir, &["checkout", "--", "link_item"]);

    let link_path = repo_dir.join("link_item");
    let link_meta = fs::symlink_metadata(&link_path).unwrap();
    assert!(
        link_meta.file_type().is_file() && !link_meta.file_type().is_symlink(),
        "expected regular file materialization under core.symlinks=false"
    );

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let idx = opened.repo.open_index().unwrap();
    assert_eq!(
        idx.entry_by_path("link_item".into())
            .expect("tracked symlink index entry")
            .mode,
        gix::index::entry::Mode::SYMLINK
    );

    // Clean baseline before chmod 000.
    let (clean, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(clean.is_empty(), "expected clean status, got: {clean:?}");

    // chmod 000 on the materialized symlink regular file must emit
    // STATUS_WT_UNREADABLE instead of letting gix-status abort on PermissionDenied.
    perms.set_mode(&link_path, 0o000, 0o644);

    let (full, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert_eq!(full.len(), 1, "got: {full:?}");
    assert_eq!(full[0].path, "link_item");
    assert_ne!(full[0].status & STATUS_WT_UNREADABLE, 0);

    let (scoped, _) = status_and_index_audit(&opened, false, Some(&["link_item"])).unwrap();
    assert_eq!(scoped.len(), 1, "got: {scoped:?}");
    assert_eq!(scoped[0].path, "link_item");
    assert_ne!(scoped[0].status & STATUS_WT_UNREADABLE, 0);

    let (unrelated, _) = status_and_index_audit(&opened, false, Some(&["target.txt"])).unwrap();
    assert!(
        unrelated.is_empty(),
        "expected unrelated path clean, got: {unrelated:?}"
    );

    // Also verify with core.trustctime=false.
    run_git(&repo_dir, &["config", "core.trustctime", "false"]);
    let opened_no_ctime = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let (full_no_ctime, _) = status_and_index_audit(&opened_no_ctime, false, None).unwrap();
    assert_eq!(full_no_ctime.len(), 1, "got: {full_no_ctime:?}");
    assert_eq!(full_no_ctime[0].path, "link_item");
    assert_ne!(full_no_ctime[0].status & STATUS_WT_UNREADABLE, 0);

    // Restore permissions so TempDir cleans up cleanly.
    perms.restore_now(&link_path);
}

#[test]
fn status_and_index_audit_refuses_uncommitted_gitattributes_clean_filter() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo_with(&tmp, "T", Some("main"), true).0;
    let marker = tmp.path().join("filter-ran");
    run_git(
        &repo_dir,
        &[
            "config",
            "filter.trap.clean",
            &format!("touch {}", marker.display()),
        ],
    );
    fs::write(repo_dir.join(".gitattributes"), "README.md filter=trap\n").unwrap();
    fs::write(repo_dir.join("README.md"), "dirty-content\n").unwrap();

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let status_err = status_and_index_audit(&opened, false, None).unwrap_err();
    assert!(
        status_err.contains("external filter"),
        "expected external filter refusal for uncommitted .gitattributes, got: {status_err}"
    );
    assert!(!marker.exists(), "external clean filter executed!");
}

#[test]
fn reference_exact_case_sensitivity_loose_and_packed() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let tip = commit_files(&repo_dir, &[("a.txt", "1\n")], "init");

    let opened = open_default(&repo_dir);
    let exact = reference_exact(&opened, "refs/heads/main").unwrap();
    assert_eq!(exact.id, Some(tip));
    // On macOS APFS (case-insensitive), `refs/heads/Main` must STILL be rejected!
    assert!(
        reference_exact(&opened, "refs/heads/Main").is_err(),
        "case-folded loose ref must be rejected"
    );

    // Pack all refs and re-verify exact matching against packed-refs!
    run_git(&repo_dir, &["pack-refs", "--all"]);
    let opened2 = open_default(&repo_dir);
    assert_eq!(
        reference_exact(&opened2, "refs/heads/main").unwrap().id,
        Some(tip)
    );
    assert!(
        reference_exact(&opened2, "refs/heads/Main").is_err(),
        "case-folded packed ref must be rejected"
    );
}

#[test]
fn status_unreadable_directory_fail_closed_and_ignored_skip() {
    if is_root() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(
        &repo_dir,
        &[(".gitignore", "ignored-dir/\ntracked-ignored/\n")],
        "init-ignore",
    );
    fs::create_dir_all(repo_dir.join("tracked-ignored")).unwrap();
    fs::write(repo_dir.join("tracked-ignored/file.txt"), "tracked\n").unwrap();
    run_git(&repo_dir, &["add", "-f", "tracked-ignored/file.txt"]);
    run_git(&repo_dir, &["commit", "-m", "track-ignored"]);

    // 1. Unreadable untracked directory -> MUST fail closed!
    let secret_dir = repo_dir.join("untracked-secret");
    fs::create_dir(&secret_dir).unwrap();
    perms.set_mode(&secret_dir, 0o000, 0o755);
    let opened = open_default(&repo_dir);
    let err = status_and_index_audit(&opened, false, None).unwrap_err();
    perms.restore_now(&secret_dir);
    fs::remove_dir(&secret_dir).unwrap();
    assert!(err.contains("inspect worktree directories"), "got: {err}");

    // 2. Unreadable IGNORED untracked directory -> skipped when include_ignored=false,
    //    rejected when include_ignored=true!
    let ign_dir = repo_dir.join("ignored-dir");
    fs::create_dir(&ign_dir).unwrap();
    perms.set_mode(&ign_dir, 0o000, 0o755);
    let (changes, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(
        changes.is_empty(),
        "expected clean status skipping ignored dir: {changes:?}"
    );
    let err_ign = status_and_index_audit(&opened, true, None).unwrap_err();
    perms.restore_now(&ign_dir);
    fs::remove_dir(&ign_dir).unwrap();
    assert!(
        err_ign.contains("inspect worktree directories"),
        "got: {err_ign}"
    );

    // 3. Unreadable TRACKED directory matching .gitignore -> MUST STILL fail closed!
    let tracked_dir = repo_dir.join("tracked-ignored");
    perms.set_mode(&tracked_dir, 0o000, 0o755);
    let err_tracked = status_and_index_audit(&opened, false, None).unwrap_err();
    perms.restore_now(&tracked_dir);
    assert!(
        err_tracked.contains("inspect worktree directories"),
        "got: {err_tracked}"
    );
}

#[test]
fn status_categories_literal_paths_and_external_clean_filter_refusal() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(
        &repo_dir,
        &[
            (".gitignore", "*.ign\n"),
            ("tracked.txt", "base\n"),
            ("[glob].txt", "base\n"),
        ],
        "init",
    );
    fs::write(repo_dir.join("tracked.txt"), "dirty\n").unwrap();
    fs::write(repo_dir.join("staged.txt"), "new\n").unwrap();
    run_git(&repo_dir, &["add", "staged.txt"]);
    fs::write(repo_dir.join("untracked.txt"), "u\n").unwrap();
    fs::write(repo_dir.join("local.ign"), "i\n").unwrap();
    fs::write(repo_dir.join("[glob].txt"), "changed\n").unwrap();

    let opened = open_default(&repo_dir);
    let (all, _) = status_and_index_audit(&opened, true, None).unwrap();
    let by_path: BTreeMap<_, _> = all.iter().map(|c| (c.path.as_str(), c.status)).collect();
    assert_ne!(by_path["tracked.txt"] & STATUS_WT_MODIFIED, 0);
    assert_ne!(by_path["staged.txt"] & STATUS_INDEX_NEW, 0);
    assert_ne!(by_path["untracked.txt"] & STATUS_WT_NEW, 0);
    assert_ne!(by_path["local.ign"] & STATUS_IGNORED, 0);
    let desc = describe_changes(&all);
    assert!(
        desc.contains("staged")
            && desc.contains("unstaged")
            && desc.contains("untracked")
            && desc.contains("ignored")
    );

    // Literal path with glob metacharacters `[glob].txt` matches ONLY itself!
    let (lit, _) = status_and_index_audit(&opened, false, Some(&["[glob].txt"])).unwrap();
    assert_eq!(lit.len(), 1);
    assert_eq!(lit[0].path, "[glob].txt");

    // External clean filter MUST be refused before status executes it!
    fs::write(repo_dir.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
    run_git(&repo_dir, &["add", ".gitattributes"]);
    run_git(&repo_dir, &["config", "filter.evil.clean", "never-run"]);
    let opened2 = open_default(&repo_dir);
    let err = status_and_index_audit(&opened2, false, None).unwrap_err();
    assert!(err.contains("external filter"), "got: {err}");
}

#[test]
fn tree_changes_history_paths_records_and_topic_blobs() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);

    // Build a history with branch + merge + deleted file + archive buckets + ticket files!
    let c1 = commit_files(
        &repo_dir,
        &[
            (
                "TASKS-1 Initial.md",
                "Topic: alpha\n\n## Description\nbody\n",
            ),
            (
                "archive/0000/TASKS-2 Archived.md",
                "# TASKS-2\n\n## Description\nok\n",
            ),
            ("foo-bar", "blob-before-dir\n"),
            ("foo/nested.txt", "nested\n"),
            ("deleted-later.txt", "gone\n"),
        ],
        "c1",
    );
    run_git(&repo_dir, &["checkout", "-b", "side"]);
    let c_side = commit_files(&repo_dir, &[("side-only/deep/file.txt", "side\n")], "side");
    run_git(&repo_dir, &["checkout", "main"]);
    fs::remove_file(repo_dir.join("deleted-later.txt")).unwrap();
    let c2 = commit_files(
        &repo_dir,
        &[("TASKS-3 New.md", "Topic: beta\n<<<<<<< conflict\n")],
        "c2",
    );
    run_git(&repo_dir, &["merge", "--no-ff", "side", "-m", "merge"]);
    let c_merge =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    let opened = open_default(&repo_dir);

    // 1. CommitInfo
    let info = commit_info(&opened, c_merge).unwrap();
    assert_eq!(info.parents, vec![c2, c_side]);

    // 2. TreeChanges (with Git tree sort order + bounded limit!)
    let t1 = commit_info(&opened, c1).unwrap().tree;
    let t2 = commit_info(&opened, c2).unwrap().tree;
    let (changes, complete) = tree_changes(&opened, Some(t1), Some(t2), 0).unwrap();
    assert!(complete);
    assert_eq!(changes.len(), 2); // deleted-later.txt removed, TASKS-3 New.md added
    let (limited, complete_lim) = tree_changes(&opened, Some(t1), Some(t2), 1).unwrap();
    assert!(!complete_lim && limited.is_empty());
    let (same, complete_same) = tree_changes(&opened, Some(t1), Some(t1), 1).unwrap();
    assert!(complete_same && same.is_empty());

    // 3. HistoryPathsUnsorted (sees deleted file + merge branch + respects depth!)
    let all_paths = history_paths_unsorted(&opened, &[c_merge], "", 10).unwrap();
    assert!(all_paths.contains(&"deleted-later.txt".to_string()));
    assert!(all_paths.contains(&"side-only/deep/file.txt".to_string()));
    let shallow_paths = history_paths_unsorted(&opened, &[c_merge], "", 0).unwrap();
    assert!(shallow_paths.contains(&"deleted-later.txt".to_string()));
    assert!(!shallow_paths.contains(&"side-only/deep/file.txt".to_string()));
    let dir_filtered = history_paths_unsorted(&opened, &[c_merge], "side-only", 5).unwrap();
    assert_eq!(dir_filtered, vec!["side-only/deep/file.txt".to_string()]);

    // 4. HistoryRecord + batch HistoryRecords + TreeTicketEntries + ambiguity!
    let t_merge = info.tree;
    let r1 = history_record(&opened, t_merge, "archive/0000", "TASKS-1 ")
        .unwrap()
        .unwrap();
    assert_eq!(r1.name, "TASKS-1 Initial.md");
    let r2 = history_record(&opened, t_merge, "archive/0000", "TASKS-2 ")
        .unwrap()
        .unwrap();
    assert_eq!(r2.name, "TASKS-2 Archived.md");
    let batch = history_records(
        &opened,
        t_merge,
        &[
            HistoryRecordRequest {
                bucket: "archive/0000".into(),
                prefix: "TASKS-1 ".into(),
            },
            HistoryRecordRequest {
                bucket: "archive/0000".into(),
                prefix: "TASKS-999 ".into(),
            },
        ],
    )
    .unwrap();
    assert_eq!(batch[0].entry.as_ref().unwrap().name, "TASKS-1 Initial.md");
    assert!(batch[1].entry.is_none() && batch[1].err.is_none());

    let ticket_entries = tree_ticket_entries(&opened, c_merge, "archive/0000", "TASKS-2 ").unwrap();
    assert_eq!(ticket_entries[0].name, "archive/0000/TASKS-2 Archived.md");
    assert_eq!(
        tree_at(&opened, c_merge, Some("archive/0000"))
            .unwrap()
            .len(),
        1
    );

    // 5. ScanTopicBlobs (clean Topic preamble truncation, conflict+topic full copy, invalid UTF-8, missing OID!)
    let bad_utf8_id = opened.repo.write_blob([0xFF, 0xFE, b'x']).unwrap().detach();
    let clean_no_topic = opened
        .repo
        .write_blob(b"# Clean\n\n## Description\nhi\n")
        .unwrap()
        .detach();
    let r3 = history_record(&opened, t_merge, "archive/0000", "TASKS-3 ")
        .unwrap()
        .unwrap();
    let missing_id = gix::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();

    let scan = scan_topic_blobs(
        &opened,
        &[clean_no_topic, r1.id, r3.id, bad_utf8_id, missing_id],
    );
    assert_eq!(scan.failed_index, Some(4));
    assert_eq!(scan.matches.len(), 3);
    // Index 1: clean Topic header -> ONLY preamble up to "\n## " copied!
    assert_eq!(scan.matches[0].index, 1);
    assert_eq!(scan.matches[0].flags, TOPIC_BLOB_TOPIC_HEADER);
    assert_eq!(scan.matches[0].data, b"Topic: alpha\n");
    // Index 2: Topic + conflict marker -> FULL blob copied!
    assert_eq!(scan.matches[1].index, 2);
    assert_eq!(
        scan.matches[1].flags,
        TOPIC_BLOB_TOPIC_HEADER | TOPIC_BLOB_CONFLICT_MARKER
    );
    assert!(scan.matches[1].data.windows(7).any(|w| w == b"<<<<<<<"));
    // Index 3: Invalid UTF-8
    assert_eq!(scan.matches[2].index, 3);
    assert_eq!(scan.matches[2].flags, TOPIC_BLOB_INVALID_UTF8);
}

#[test]
fn validate_index_format_bytes_and_edit_tree() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(
        &repo_dir,
        &[("a/b.txt", "1\n"), ("keep.txt", "2\n")],
        "init",
    );

    // Valid real Git v2 index passes; v4 index passes!
    let v2_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v2_bytes, gix::hash::Kind::Sha1).unwrap();
    run_git(&repo_dir, &["update-index", "--index-version", "4"]);
    let v4_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v4_bytes, gix::hash::Kind::Sha1).unwrap();

    // Synthesize split (`link`), sparse (`sdir`), and unknown (`XXXX`) extensions -> MUST reject!
    let make_empty_index_with_ext = |sig: &[u8; 4]| {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"DIRC");
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(sig);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&[0u8; 20]);
        buf
    };
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"link"), gix::hash::Kind::Sha1)
            .unwrap_err()
            .contains("split")
    );
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"sdir"), gix::hash::Kind::Sha1)
            .unwrap_err()
            .contains("sparse")
    );
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"XXXX"), gix::hash::Kind::Sha1)
            .unwrap_err()
            .contains("unsupported Git index extension")
    );
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"TREE"), gix::hash::Kind::Sha1)
            .is_ok()
    );

    // EditTree: nested upsert + delete pruning empty subdir!
    let opened = open_default(&repo_dir);
    let head_tree = opened
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let new_blob = opened.repo.write_blob(b"exec\n").unwrap().detach();
    let edited = edit_tree(
        &opened,
        Some(head_tree),
        &[
            TreeEdit {
                path: "a/b.txt".into(),
                entry: None,
            },
            TreeEdit {
                path: "bin/run.sh".into(),
                entry: Some((new_blob, 0o100755)),
            },
        ],
    )
    .unwrap();
    let changes = tree_changes(&opened, Some(head_tree), Some(edited), 0)
        .unwrap()
        .0;
    let names: Vec<_> = changes
        .iter()
        .map(|c| {
            c.after
                .as_ref()
                .or(c.before.as_ref())
                .unwrap()
                .name
                .as_str()
        })
        .collect();
    assert!(
        names.contains(&"a") && names.contains(&"bin"),
        "got: {names:?}"
    );
    // Reject invalid literal path `.git/evil`!
    assert!(
        edit_tree(
            &opened,
            Some(head_tree),
            &[TreeEdit {
                path: ".git/evil".into(),
                entry: Some((new_blob, 0o100644))
            }],
        )
        .is_err()
    );
}

fn append_index_extension(index_path: &Path, ext_name: &[u8; 4], ext_body: &[u8]) -> Vec<u8> {
    let orig = fs::read(index_path).unwrap();
    assert!(orig.len() >= 32);
    let mut next = orig[..orig.len() - 20].to_vec();
    next.extend_from_slice(ext_name);
    next.extend_from_slice(&(ext_body.len() as u32).to_be_bytes());
    next.extend_from_slice(ext_body);
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(&next);
    let digest = hasher.try_finalize().unwrap();
    next.extend_from_slice(digest.as_bytes());
    fs::write(index_path, &next).unwrap();
    next
}

#[test]
fn validate_index_format_wired_into_inspect_sparse_merge_and_store() {
    for (ext, expected_substr) in [
        (b"link", "split Git index"),
        (b"sdir", "sparse Git index"),
        (b"XXXX", "unsupported Git index extension"),
    ] {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_git_repo(&repo_dir, false);
        run_git(&repo_dir, &["config", "user.name", "Test"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.invalid"]);
        let base = commit_files(&repo_dir, &[("a.txt", "base\n")], "base");
        run_git(&repo_dir, &["checkout", "-b", "topic"]);
        let topic_tip = commit_files(&repo_dir, &[("b.txt", "topic\n")], "topic");
        run_git(&repo_dir, &["checkout", "main"]);
        let main_tip = commit_files(&repo_dir, &[("c.txt", "main\n")], "main");

        let opened = open_default(&repo_dir);
        let base_tree = opened
            .repo
            .find_commit(base)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        let main_tree = opened
            .repo
            .find_commit(main_tip)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();

        // Initialize TaskStore WITH checked-out `tasks` worktree before modifying indexes.
        let env = clean_env_minimal();
        let sig_env = SignatureEnv {
            fallback_unix_secs: 1700000000,
            ..Default::default()
        };
        let mut store =
            TaskStore::init(&opened, &env, "TASKS", Some("main"), &sig_env, true).unwrap();
        let before_tasks_head = store.head_id;

        // 1. Main repo index with unsupported extension -> inspect & sparse_merge fail closed!
        let main_index = opened.git_dir.join("index");
        let expected_main_bytes = append_index_extension(&main_index, ext, b"payload");

        let status_err = status_and_index_audit(&opened, false, None).unwrap_err();
        assert!(
            status_err.contains(expected_substr),
            "status_and_index_audit ({:?}) got: {status_err}",
            std::str::from_utf8(ext)
        );
        assert_eq!(fs::read(&main_index).unwrap(), expected_main_bytes);

        let merge_err = merge_clean_into_index(&opened, topic_tip).unwrap_err();
        assert!(
            merge_err.to_string().contains(expected_substr),
            "merge_clean_into_index ({:?}) got: {merge_err}",
            std::str::from_utf8(ext)
        );
        assert!(!opened.git_dir.join("MERGE_HEAD").exists());
        assert_eq!(fs::read(&main_index).unwrap(), expected_main_bytes);

        let checkout_err = sparse_checkout_trees(&opened, main_tree, base_tree).unwrap_err();
        assert!(
            checkout_err.to_string().contains(expected_substr),
            "sparse_checkout_trees ({:?}) got: {checkout_err}",
            std::str::from_utf8(ext)
        );
        assert_eq!(fs::read(&main_index).unwrap(), expected_main_bytes);

        // 2. Checked-out `tasks` worktree index with unsupported extension -> TaskStore fails closed!
        let tasks_wt_index = opened.common_dir.join("worktrees/tasks/index");
        let expected_wt_bytes = append_index_extension(&tasks_wt_index, ext, b"payload");
        let store_err = store
            .commit_changes(
                &[("TASKS-1 Blocked.md", b"# TASKS-1: Blocked\n")],
                &[],
                "blocked task",
                &sig_env,
            )
            .unwrap_err();
        assert!(
            store_err.contains(expected_substr),
            "TaskStore::create ({:?}) got: {store_err}",
            std::str::from_utf8(ext)
        );
        assert_eq!(store.head_id, before_tasks_head);
        assert_eq!(
            reference_exact(&opened, "refs/heads/tasks").unwrap().id,
            Some(before_tasks_head)
        );
        assert_eq!(fs::read(&tasks_wt_index).unwrap(), expected_wt_bytes);
    }

    // Also verify real `git update-index --split-index` fails closed in status_and_index_audit.
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("split-repo");
    init_git_repo(&repo_dir, false);
    commit_files(&repo_dir, &[("a.txt", "1\n")], "init");
    run_git(&repo_dir, &["update-index", "--split-index"]);
    let opened = open_default(&repo_dir);
    let err = status_and_index_audit(&opened, false, None).unwrap_err();
    assert!(
        err.contains("split Git index"),
        "real split-index should fail closed, got: {err}"
    );
}

#[test]
fn validate_index_format_file_live_split_and_sparse_indexes() {
    // 1. Live split index created by `git update-index --split-index`.
    let tmp_split = TempDir::new().unwrap();
    let split_repo = tmp_split.path().join("split-repo");
    init_git_repo(&split_repo, false);
    commit_files(
        &split_repo,
        &[("a.txt", "1\n"), ("dir/b.txt", "2\n")],
        "init",
    );

    let opened_split = open_default(&split_repo);
    validate_index_format_file(
        &opened_split.repo.index_path(),
        opened_split.repo.object_hash(),
    )
    .unwrap();

    run_git(&split_repo, &["update-index", "--split-index"]);
    let split_err = validate_index_format_file(
        &opened_split.repo.index_path(),
        opened_split.repo.object_hash(),
    )
    .unwrap_err();
    assert!(
        split_err.contains("split Git index"),
        "expected split Git index rejection, got: {split_err}"
    );

    // 2. Live sparse index created by `git sparse-checkout init --cone --sparse-index`.
    let tmp_sparse = TempDir::new().unwrap();
    let sparse_repo = tmp_sparse.path().join("sparse-repo");
    init_git_repo(&sparse_repo, false);
    commit_files(
        &sparse_repo,
        &[
            ("root.txt", "root\n"),
            ("keep/file.txt", "keep\n"),
            ("skip/nested/file.txt", "skip\n"),
        ],
        "base",
    );
    run_git(&sparse_repo, &["checkout", "-b", "topic"]);
    let topic_tip = commit_files(&sparse_repo, &[("keep/topic.txt", "topic\n")], "topic");
    run_git(&sparse_repo, &["checkout", "main"]);

    run_git(
        &sparse_repo,
        &["sparse-checkout", "init", "--cone", "--sparse-index"],
    );
    run_git(&sparse_repo, &["sparse-checkout", "set", "keep"]);

    let opened_sparse = open_default(&sparse_repo);
    let sparse_err = validate_index_format_file(
        &opened_sparse.repo.index_path(),
        opened_sparse.repo.object_hash(),
    )
    .unwrap_err();
    assert!(
        sparse_err.contains("sparse Git index"),
        "expected live sparse Git index rejection from validate_index_format_file, got: {sparse_err}"
    );
    let status_err = status_and_index_audit(&opened_sparse, false, None).unwrap_err();
    assert!(
        status_err.contains("sparse Git index"),
        "expected status_and_index_audit rejection on live sparse index, got: {status_err}"
    );
    let merge_err = merge_clean_into_index(&opened_sparse, topic_tip).unwrap_err();
    assert!(
        merge_err.to_string().contains("sparse Git index"),
        "expected merge_clean_into_index rejection on live sparse index, got: {merge_err}"
    );
}

#[test]
fn status_and_index_audit_detects_intent_to_add_files() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo, false);
    commit_files(&repo, &[("README.md", "base\n")], "init");

    fs::write(repo.join("intent.txt"), "uncommitted\n").unwrap();
    fs::write(repo.join("empty-intent.txt"), "").unwrap();
    fs::create_dir_all(repo.join("sub")).unwrap();
    fs::write(repo.join("sub/nested-intent.txt"), "nested\n").unwrap();
    run_git(
        &repo,
        &[
            "add",
            "-N",
            "intent.txt",
            "empty-intent.txt",
            "sub/nested-intent.txt",
        ],
    );

    let opened = open_default(&repo);
    let (changes, audit) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(
        audit.has_intent_to_add,
        "expected has_intent_to_add=true in IndexAudit"
    );
    let by_path: BTreeMap<_, _> = changes
        .iter()
        .map(|c| (c.path.as_str(), c.status))
        .collect();
    for path in ["intent.txt", "empty-intent.txt", "sub/nested-intent.txt"] {
        let status = by_path
            .get(path)
            .copied()
            .unwrap_or_else(|| panic!("missing intent-to-add path {path:?} in {changes:?}"));
        assert_eq!(
            status, STATUS_WT_NEW,
            "expected STATUS_WT_NEW for {path:?}, got {status:#x}"
        );
    }
    assert!(
        describe_changes(&changes).contains("untracked"),
        "got: {}",
        describe_changes(&changes)
    );

    // Scoped literal paths report matching intent-to-add entries and keep unrelated scopes empty.
    let (scoped_file, scoped_audit) =
        status_and_index_audit(&opened, false, Some(&["intent.txt"])).unwrap();
    assert!(scoped_audit.has_intent_to_add);
    assert_eq!(scoped_file.len(), 1);
    assert_eq!(scoped_file[0].path, "intent.txt");
    assert_eq!(scoped_file[0].status, STATUS_WT_NEW);

    let (scoped_dir, _) = status_and_index_audit(&opened, false, Some(&["sub"])).unwrap();
    assert_eq!(scoped_dir.len(), 1);
    assert_eq!(scoped_dir[0].path, "sub/nested-intent.txt");
    assert_eq!(scoped_dir[0].status, STATUS_WT_NEW);

    let (unrelated, unrelated_audit) =
        status_and_index_audit(&opened, false, Some(&["README.md"])).unwrap();
    assert!(unrelated.is_empty(), "got: {unrelated:?}");
    assert!(unrelated_audit.has_intent_to_add);

    // Removing an intent-to-add file from disk still reports it as deleted.
    fs::remove_file(repo.join("empty-intent.txt")).unwrap();
    let (after_rm, audit_rm) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(audit_rm.has_intent_to_add);
    let by_path_rm: BTreeMap<_, _> = after_rm
        .iter()
        .map(|c| (c.path.as_str(), c.status))
        .collect();
    assert_ne!(by_path_rm["empty-intent.txt"] & STATUS_WT_DELETED, 0);
    assert_eq!(by_path_rm["intent.txt"], STATUS_WT_NEW);

    // Staging and committing clears intent-to-add from both status and IndexAudit.
    run_git(&repo, &["rm", "--cached", "empty-intent.txt"]);
    run_git(&repo, &["add", "intent.txt", "sub/nested-intent.txt"]);
    run_git(&repo, &["commit", "-m", "commit intent files"]);
    let (clean, clean_audit) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(clean.is_empty(), "expected clean status, got: {clean:?}");
    assert!(!clean_audit.has_intent_to_add);
}

#[test]
fn validate_literal_path_and_readable_dir_match_dot_git_case_insensitively() {
    for bad in [
        ".git",
        ".GIT",
        ".Git",
        ".gIt",
        ".GIT/config",
        "sub/.GIT",
        "sub/.Git/HEAD",
    ] {
        let err = validate_literal_path(bad).unwrap_err();
        assert!(
            err.contains("invalid literal repository path"),
            "expected rejection for {bad:?}, got: {err}"
        );
    }
    for ok in [
        ".gitignore",
        ".gitattributes",
        ".github/workflows/ci.yml",
        "sub/.gitkeep",
    ] {
        validate_literal_path(ok).unwrap_or_else(|e| panic!("unexpected error for {ok:?}: {e}"));
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo, false);
    commit_files(&repo, &[("README.md", "base\n")], "init");
    let opened = open_default(&repo);

    for bad in [".GIT/config", "sub/.Git"] {
        let err = status_and_index_audit(&opened, false, Some(&[bad])).unwrap_err();
        assert!(
            err.contains("invalid literal repository path"),
            "expected status_and_index_audit rejection for {bad:?}, got: {err}"
        );
    }

    if !is_root() {
        let mut perms = PermissionsGuard::new();
        let upper_dot_git = repo.join("sub/.GIT");
        fs::create_dir_all(&upper_dot_git).unwrap();
        perms.set_mode(&upper_dot_git, 0o000, 0o755);
        let index = opened.repo.open_index().unwrap();
        let res = check_readable_directories(&opened, &index, true);
        perms.restore_now(&upper_dot_git);
        res.expect("visit_readable_dir should skip .GIT directories like .git");
    }
}

#[test]
fn permissions_guard_restores_nested_locked_dirs_on_panic() {
    if is_root() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let parent = tmp.path().join("locked-parent");
    let child = parent.join("locked-child");
    fs::create_dir_all(&child).unwrap();
    let file = child.join("secret.txt");
    fs::write(&file, "secret\n").unwrap();

    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut perms = PermissionsGuard::new();
        // Lock child first, then parent, so drop must restore parent before child.
        perms.set_mode(&file, 0o000, 0o644);
        perms.set_mode(&child, 0o000, 0o755);
        perms.set_mode(&parent, 0o000, 0o755);
        panic!("simulated assertion failure");
    }));
    assert!(res.is_err());

    assert_eq!(fs::read_to_string(&file).unwrap(), "secret\n");
    tmp.close()
        .expect("TempDir must remove cleanly after unwind");
}
