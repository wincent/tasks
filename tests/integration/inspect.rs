use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use crate::common::make_fifo;
use crate::fixtures::{
    PermissionsGuard, clean_env, clean_env_minimal, commit_files, init_basic_repo, init_git_repo,
    init_tasks_repo_with, open_default, run_git, skip_if_root,
};
use tasks::discovery::{OpenHooks, OpenedRepository, open_fail_closed};
use tasks::inspect::{
    ExpectedWorktreePaths, STATUS_IGNORED, STATUS_INDEX_MODIFIED, STATUS_INDEX_NEW,
    STATUS_WT_DELETED, STATUS_WT_MODIFIED, STATUS_WT_NEW, STATUS_WT_UNREADABLE,
    check_readable_directories, check_readable_path_directories, describe_changes, read_head,
    reference_exact, remove_worktree_with_cwd, status_and_index_audit,
    status_and_index_audit_mandatory_untracked, validate_literal_path,
};
use tasks::safe_fs::MAX_CONFIG_BYTES;
use tasks::sparse_merge::{merge_clean_into_index, sparse_checkout_trees};
use tasks::store::TaskStore;
use tasks::transactions::{SignatureEnv, validate_index_format_bytes, validate_index_format_file};
use tempfile::TempDir;

#[test]
fn inspect_validates_literal_path_readability_and_emits_wt_unreadable() {
    if skip_if_root("inspect_validates_literal_path_readability_and_emits_wt_unreadable") {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let (repo_dir, home) = init_basic_repo(&tmp);
    commit_files(
        &repo_dir,
        &[
            ("content.txt", "hello\n"),
            ("other.txt", "other\n"),
            ("deep/sub/one.txt", "tracked\n"),
        ],
        "seed files",
    );

    let env = clean_env(&home);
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
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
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
    if skip_if_root(
        "status_and_index_audit_detects_unreadable_tracked_files_under_trustctime_false_and_preserves_scoped_boundaries",
    ) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let (repo_dir, home) = init_basic_repo(&tmp);
    run_git(&repo_dir, &["config", "core.trustctime", "false"]);
    commit_files(
        &repo_dir,
        &[
            ("root.txt", "root\n"),
            ("sub/a.txt", "alpha\n"),
            ("sub/b.txt", "beta\n"),
            ("sub-other/c.txt", "gamma\n"),
        ],
        "seed files",
    );

    let env = clean_env(&home);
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
    if skip_if_root(
        "status_and_index_audit_detects_unreadable_tracked_symlink_under_core_symlinks_false",
    ) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let (repo_dir, home) = init_basic_repo(&tmp);

    fs::write(repo_dir.join("target.txt"), "hello\n").unwrap();
    symlink("target.txt", repo_dir.join("link_item")).unwrap();
    run_git(&repo_dir, &["add", "target.txt", "link_item"]);
    run_git(&repo_dir, &["commit", "-m", "add symlink"]);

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

    let env = clean_env(&home);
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
    if skip_if_root("status_unreadable_directory_fail_closed_and_ignored_skip") {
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
fn validate_index_format_bytes_accepts_v2_v4_and_known_extensions_and_rejects_unsupported() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(
        &repo_dir,
        &[("a/b.txt", "1\n"), ("keep.txt", "2\n")],
        "init",
    );

    // Valid real Git v2 and v4 indexes pass.
    let v2_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v2_bytes, gix::hash::Kind::Sha1).unwrap();
    run_git(&repo_dir, &["update-index", "--index-version", "4"]);
    let v4_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v4_bytes, gix::hash::Kind::Sha1).unwrap();

    // Synthesize split (`link`), sparse (`sdir`), and unknown (`XXXX`) extensions -> must reject.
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
}

#[test]
fn validate_index_format_wired_into_inspect_sparse_merge_and_store() {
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
    let mut store = TaskStore::init(&opened, &env, "TASKS", Some("main"), &sig_env, true).unwrap();
    let before_tasks_head = store.head_id;

    let main_index = opened.git_dir.join("index");
    let orig_main_bytes = fs::read(&main_index).unwrap();
    let tasks_wt_index = opened.common_dir.join("worktrees/tasks/index");
    let orig_wt_bytes = fs::read(&tasks_wt_index).unwrap();

    for (ext, expected_substr) in [
        (b"link", "split Git index"),
        (b"sdir", "sparse Git index"),
        (b"XXXX", "unsupported Git index extension"),
    ] {
        // 1. Main repo index with unsupported extension -> inspect & sparse_merge fail closed!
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
        fs::write(&main_index, &orig_main_bytes).unwrap();

        // 2. Checked-out `tasks` worktree index with unsupported extension -> TaskStore fails closed!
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
        fs::write(&tasks_wt_index, &orig_wt_bytes).unwrap();
    }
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
    let split_status_err = status_and_index_audit(&opened_split, false, None).unwrap_err();
    assert!(
        split_status_err.contains("split Git index"),
        "expected status_and_index_audit rejection on live split index, got: {split_status_err}"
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

    if !skip_if_root(
        "unreadable .GIT directory check in validate_literal_path_and_readable_dir_match_dot_git_case_insensitively",
    ) {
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
fn status_and_readable_dir_checks_reject_fifo_and_oversized_worktree_rules() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo, false);
    commit_files(
        &repo,
        &[("README.md", "base\n"), ("sub/tracked.txt", "tracked\n")],
        "init",
    );
    fs::create_dir_all(repo.join("sub/child")).unwrap();
    let opened = open_default(&repo);
    let index = opened.repo.open_index().unwrap();

    // 1. FIFO and oversized `.gitignore` / `.gitattributes` in both root and
    //    nested directories must fail closed without blocking across full walk,
    //    scoped literal-path walk, and status_and_index_audit.
    for (dir_rel, scoped_path) in [("", "README.md"), ("sub", "sub/tracked.txt")] {
        let target_dir = if dir_rel.is_empty() {
            repo.clone()
        } else {
            repo.join(dir_rel)
        };
        for rule_name in [".gitignore", ".gitattributes"] {
            let rule_path = target_dir.join(rule_name);

            // FIFO (with no writer): must fail closed immediately instead of hanging in open(2).
            make_fifo(&rule_path);
            let full_err = status_and_index_audit(&opened, false, None).unwrap_err();
            assert!(
                full_err.contains("non-regular") && full_err.contains(rule_name),
                "expected non-regular error for full status on FIFO {rule_path:?}, got: {full_err}"
            );
            let scoped_err =
                status_and_index_audit(&opened, false, Some(&[scoped_path])).unwrap_err();
            assert!(
                scoped_err.contains("non-regular") && scoped_err.contains(rule_name),
                "expected non-regular error for scoped status on FIFO {rule_path:?}, got: {scoped_err}"
            );
            let walk_err = check_readable_directories(&opened, &index, false).unwrap_err();
            assert!(
                walk_err.contains("non-regular") && walk_err.contains(rule_name),
                "got: {walk_err}"
            );
            let path_err =
                check_readable_path_directories(&opened, &index, &[scoped_path], false, false)
                    .unwrap_err();
            assert!(
                path_err.contains("non-regular") && path_err.contains(rule_name),
                "got: {path_err}"
            );
            fs::remove_file(&rule_path).unwrap();

            // Oversized regular file (> MAX_CONFIG_BYTES): must fail closed.
            fs::File::create(&rule_path)
                .unwrap()
                .set_len(MAX_CONFIG_BYTES + 1)
                .unwrap();
            let full_big = status_and_index_audit(&opened, false, None).unwrap_err();
            assert!(
                full_big.contains("oversized") && full_big.contains(rule_name),
                "expected oversized error for full status on {rule_path:?}, got: {full_big}"
            );
            let scoped_big =
                status_and_index_audit(&opened, false, Some(&[scoped_path])).unwrap_err();
            assert!(
                scoped_big.contains("oversized") && scoped_big.contains(rule_name),
                "expected oversized error for scoped status on {rule_path:?}, got: {scoped_big}"
            );
            fs::remove_file(&rule_path).unwrap();
        }
    }

    // 2. When external filters are configured, scoped `status_and_index_audit`
    //    audits index attributes with WorktreeThenIdMapping; a FIFO `.gitattributes`
    //    in another tracked directory must fail closed without hanging.
    run_git(&repo, &["config", "filter.trap.clean", "false"]);
    let opened_with_filter = open_default(&repo);
    let sub_attrs = repo.join("sub/.gitattributes");
    make_fifo(&sub_attrs);
    let filter_err =
        status_and_index_audit(&opened_with_filter, false, Some(&["README.md"])).unwrap_err();
    assert!(
        filter_err.contains("non-regular") && filter_err.contains(".gitattributes"),
        "expected non-regular error before external-filter attribute audit, got: {filter_err}"
    );
    fs::remove_file(&sub_attrs).unwrap();
    run_git(&repo, &["config", "--unset", "filter.trap.clean"]);

    // 3. Symlinks (even pointing to a FIFO) and directories named `.gitignore`
    //    or `.gitattributes` are ignored (matching Git).
    let outside_fifo = tmp.path().join("outside-rule.fifo");
    make_fifo(&outside_fifo);
    for rule_name in [".gitignore", ".gitattributes"] {
        let root_rule = repo.join(rule_name);
        symlink(&outside_fifo, &root_rule).unwrap();
        let (changes, _) = status_and_index_audit(&opened, false, None).unwrap();
        assert!(
            changes.iter().any(|c| c.path == rule_name),
            "expected untracked symlink {rule_name} in status, got: {changes:?}"
        );
        fs::remove_file(&root_rule).unwrap();

        fs::create_dir(&root_rule).unwrap();
        let (dir_changes, _) = status_and_index_audit(&opened, false, None).unwrap();
        assert!(
            dir_changes.is_empty(),
            "empty dir should be clean: {dir_changes:?}"
        );
        fs::remove_dir(&root_rule).unwrap();
    }
}

struct BroadPathspecFixture {
    // Drop `perms` before `_tmp` so permissions are restored before TempDir cleanup.
    perms: PermissionsGuard,
    opened: OpenedRepository,
    repo_dir: PathBuf,
    _tmp: TempDir,
}

fn setup_broad_pathspec_fixture() -> BroadPathspecFixture {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    run_git(&repo_dir, &["config", "core.trustctime", "false"]);

    let mut initial_files: Vec<(String, String)> = Vec::new();
    initial_files.push((
        ".gitignore".to_string(),
        "*.ign\nignored-dir/\n".to_string(),
    ));
    // 25 root tickets + 25 archive/0000-0999 tickets + 15 archive/1000-1999 tickets
    for i in 1..=25 {
        initial_files.push((format!("TASKS-{i:03} Root.md"), format!("# Root {i}\n")));
    }
    for i in 1..=25 {
        initial_files.push((
            format!("archive/0000-0999/TASKS-{i:03} ArchA.md"),
            format!("# ArchA {i}\n"),
        ));
    }
    for i in 1..=15 {
        initial_files.push((
            format!("archive/1000-1999/TASKS-{i:03} ArchB.md"),
            format!("# ArchB {i}\n"),
        ));
    }
    // Special in-scope files and unrelated tracked files in root, same bucket,
    // other bucket, and `storage/`.
    initial_files.push(("[glob].md".to_string(), "glob-base\n".to_string()));
    initial_files.push(("dir-was-file".to_string(), "was-a-file\n".to_string()));
    initial_files.push(("locked-ancestor-file".to_string(), "locked\n".to_string()));
    initial_files.push((
        "unrelated-root.txt".to_string(),
        "root-secret\n".to_string(),
    ));
    initial_files.push((
        "archive/0000-0999/unrelated-in-bucket.txt".to_string(),
        "bucket-secret\n".to_string(),
    ));
    initial_files.push((
        "archive/2000-2999/unrelated-other-bucket.txt".to_string(),
        "other-bucket-secret\n".to_string(),
    ));
    initial_files.push((
        "storage/1/artifact.bin".to_string(),
        "stored-artifact\n".to_string(),
    ));
    let commit_refs: Vec<(&str, &str)> = initial_files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    commit_files(&repo_dir, &commit_refs, "init-large-set");

    // Unrelated chmod 000 tracked files across every region of the worktree,
    // plus an unreadable tracked regular file that appears as a path ancestor
    // of a requested literal path (`locked-ancestor-file/child.md`).
    for rel in [
        "locked-ancestor-file",
        "unrelated-root.txt",
        "archive/0000-0999/unrelated-in-bucket.txt",
        "archive/2000-2999/unrelated-other-bucket.txt",
        "storage/1/artifact.bin",
    ] {
        perms.set_mode(repo_dir.join(rel), 0o000, 0o644);
    }

    // Unrelated unreadable directories, FIFO `.gitignore` traps inside
    // unreferenced directories, and a symlink to an external locked directory.
    let storage_locked = repo_dir.join("storage/locked");
    fs::create_dir_all(&storage_locked).unwrap();
    fs::write(storage_locked.join("hidden"), "x\n").unwrap();
    perms.set_mode(&storage_locked, 0o000, 0o755);

    make_fifo(&repo_dir.join("storage/.gitignore"));
    fs::write(repo_dir.join("storage/untracked.txt"), "u\n").unwrap();

    let unref_bucket_locked = repo_dir.join("archive/2000-2999/locked");
    fs::create_dir_all(&unref_bucket_locked).unwrap();
    perms.set_mode(&unref_bucket_locked, 0o000, 0o755);

    let unref_nested = repo_dir.join("archive/0000-0999/unreferenced-sub");
    fs::create_dir_all(&unref_nested).unwrap();
    make_fifo(&unref_nested.join(".gitignore"));
    fs::write(unref_nested.join("untracked.txt"), "u\n").unwrap();

    let outside_locked = tmp.path().join("outside-locked");
    fs::create_dir(&outside_locked).unwrap();
    perms.set_mode(&outside_locked, 0o000, 0o755);
    symlink(&outside_locked, repo_dir.join("link-to-locked")).unwrap();

    // Unrelated untracked chmod 000 file at root and in same bucket.
    let unrelated_untracked_root = repo_dir.join("unrelated-untracked.txt");
    fs::write(&unrelated_untracked_root, "u\n").unwrap();
    perms.set_mode(&unrelated_untracked_root, 0o000, 0o644);

    // In-scope changes across root and archive buckets.
    fs::write(repo_dir.join("TASKS-001 Root.md"), "# Root 1 dirty\n").unwrap();
    perms.set_mode(repo_dir.join("TASKS-002 Root.md"), 0o000, 0o644);
    fs::write(repo_dir.join("[glob].md"), "glob-dirty\n").unwrap();
    fs::write(repo_dir.join("TASKS-999 Untracked.md"), "# New\n").unwrap();
    fs::write(repo_dir.join("TASKS-998.ign"), "# Ignored\n").unwrap();

    // Tracked file replaced by a directory containing an in-scope child.
    fs::remove_file(repo_dir.join("dir-was-file")).unwrap();
    fs::create_dir(repo_dir.join("dir-was-file")).unwrap();
    fs::write(repo_dir.join("dir-was-file/child.md"), "# Child\n").unwrap();

    // Ignored directory containing an in-scope file.
    fs::create_dir(repo_dir.join("ignored-dir")).unwrap();
    fs::write(repo_dir.join("ignored-dir/item.md"), "# Ignored dir item\n").unwrap();

    // Archived changes: staged mod, unstaged mod, unreadable tracked, untracked, ignored.
    fs::write(
        repo_dir.join("archive/0000-0999/TASKS-001 ArchA.md"),
        "# ArchA 1 staged\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "archive/0000-0999/TASKS-001 ArchA.md"]);
    perms.set_mode(
        repo_dir.join("archive/0000-0999/TASKS-002 ArchA.md"),
        0o000,
        0o644,
    );
    fs::write(
        repo_dir.join("archive/1000-1999/TASKS-001 ArchB.md"),
        "# ArchB 1 dirty\n",
    )
    .unwrap();
    fs::write(
        repo_dir.join("archive/1000-1999/TASKS-999 NewArchB.md"),
        "# New ArchB\n",
    )
    .unwrap();
    fs::write(
        repo_dir.join("archive/1000-1999/TASKS-998.ign"),
        "# Ignored ArchB\n",
    )
    .unwrap();

    let opened = open_default(&repo_dir);
    BroadPathspecFixture {
        perms,
        opened,
        repo_dir,
        _tmp: tmp,
    }
}

fn archive_bucket_pathspecs() -> Vec<String> {
    let mut sub_owned: Vec<String> = (1..=25)
        .map(|i| format!("archive/0000-0999/TASKS-{i:03} ArchA.md"))
        .collect();
    sub_owned.extend((1..=15).map(|i| format!("archive/1000-1999/TASKS-{i:03} ArchB.md")));
    sub_owned.push("archive/1000-1999/TASKS-999 NewArchB.md".to_string());
    sub_owned.push("archive/1000-1999/TASKS-998.ign".to_string());
    assert!(sub_owned.len() > 32);
    sub_owned
}

#[test]
fn status_and_index_audit_broad_mixed_pathspecs_preserve_scoping_and_unreadable_files() {
    if skip_if_root(
        "status_and_index_audit_broad_mixed_pathspecs_preserve_scoping_and_unreadable_files",
    ) {
        return;
    }
    let fix = setup_broad_pathspec_fixture();

    // Mixed root + archive/<bucket>/ selection (>32 entries) with storage/ exclusion.
    let mut mixed_owned: Vec<String> = (1..=25).map(|i| format!("TASKS-{i:03} Root.md")).collect();
    mixed_owned.extend((1..=10).map(|i| format!("archive/0000-0999/TASKS-{i:03} ArchA.md")));
    mixed_owned.extend((1..=10).map(|i| format!("archive/1000-1999/TASKS-{i:03} ArchB.md")));
    mixed_owned.extend(
        [
            "[glob].md",
            "TASKS-999 Untracked.md",
            "TASKS-998.ign",
            "dir-was-file/child.md",
            "locked-ancestor-file/child.md",
            "ignored-dir/item.md",
            "archive/1000-1999/TASKS-999 NewArchB.md",
            "archive/1000-1999/TASKS-998.ign",
            "nonexistent-ticket.md",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    assert!(mixed_owned.len() > 32);
    let mixed_refs: Vec<&str> = mixed_owned.iter().map(String::as_str).collect();

    let (mixed_with_ign, mixed_audit) =
        status_and_index_audit(&fix.opened, true, Some(&mixed_refs)).unwrap();
    assert!(!mixed_audit.has_assume_valid);
    let mixed_map: BTreeMap<_, _> = mixed_with_ign
        .iter()
        .map(|c| (c.path.as_str(), c.status))
        .collect();
    assert_eq!(mixed_map.len(), 12, "got: {mixed_with_ign:?}");
    assert_ne!(mixed_map["TASKS-001 Root.md"] & STATUS_WT_MODIFIED, 0);
    assert_ne!(mixed_map["TASKS-002 Root.md"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(mixed_map["[glob].md"] & STATUS_WT_MODIFIED, 0);
    assert_ne!(mixed_map["TASKS-999 Untracked.md"] & STATUS_WT_NEW, 0);
    assert_ne!(mixed_map["TASKS-998.ign"] & STATUS_IGNORED, 0);
    assert_ne!(mixed_map["dir-was-file/child.md"] & STATUS_WT_NEW, 0);
    assert_ne!(mixed_map["ignored-dir/item.md"] & STATUS_IGNORED, 0);
    assert_ne!(
        mixed_map["archive/0000-0999/TASKS-001 ArchA.md"] & STATUS_INDEX_MODIFIED,
        0
    );
    assert_ne!(
        mixed_map["archive/0000-0999/TASKS-002 ArchA.md"] & STATUS_WT_UNREADABLE,
        0
    );
    assert_ne!(
        mixed_map["archive/1000-1999/TASKS-001 ArchB.md"] & STATUS_WT_MODIFIED,
        0
    );
    assert_ne!(
        mixed_map["archive/1000-1999/TASKS-999 NewArchB.md"] & STATUS_WT_NEW,
        0
    );
    assert_ne!(
        mixed_map["archive/1000-1999/TASKS-998.ign"] & STATUS_IGNORED,
        0
    );

    let (mixed_no_ign, _) = status_and_index_audit(&fix.opened, false, Some(&mixed_refs)).unwrap();
    assert_eq!(mixed_no_ign.len(), 9, "got: {mixed_no_ign:?}");
    assert!(!mixed_no_ign.iter().any(|c| c.path.ends_with(".ign")));
    assert!(!mixed_no_ign.iter().any(|c| c.path == "ignored-dir/item.md"));
}

#[test]
fn status_and_index_audit_broad_subdir_pathspecs_collapse_parent_dirs() {
    if skip_if_root("status_and_index_audit_broad_subdir_pathspecs_collapse_parent_dirs") {
        return;
    }
    let fix = setup_broad_pathspec_fixture();
    let sub_owned = archive_bucket_pathspecs();
    let sub_refs: Vec<&str> = sub_owned.iter().map(String::as_str).collect();

    let (sub_changes, _) = status_and_index_audit(&fix.opened, true, Some(&sub_refs)).unwrap();
    let sub_map: BTreeMap<_, _> = sub_changes
        .iter()
        .map(|c| (c.path.as_str(), c.status))
        .collect();
    assert_eq!(sub_map.len(), 5, "got: {sub_changes:?}");
    assert_ne!(
        sub_map["archive/0000-0999/TASKS-001 ArchA.md"] & STATUS_INDEX_MODIFIED,
        0
    );
    assert_ne!(
        sub_map["archive/0000-0999/TASKS-002 ArchA.md"] & STATUS_WT_UNREADABLE,
        0
    );
    assert_ne!(
        sub_map["archive/1000-1999/TASKS-001 ArchB.md"] & STATUS_WT_MODIFIED,
        0
    );
    assert_ne!(
        sub_map["archive/1000-1999/TASKS-999 NewArchB.md"] & STATUS_WT_NEW,
        0
    );
    assert_ne!(
        sub_map["archive/1000-1999/TASKS-998.ign"] & STATUS_IGNORED,
        0
    );
}

#[test]
fn status_and_index_audit_broad_pathspecs_fail_closed_on_unreadable_ancestor_dir() {
    if skip_if_root("status_and_index_audit_broad_pathspecs_fail_closed_on_unreadable_ancestor_dir")
    {
        return;
    }
    let mut fix = setup_broad_pathspec_fixture();
    let sub_owned = archive_bucket_pathspecs();
    let sub_refs: Vec<&str> = sub_owned.iter().map(String::as_str).collect();

    // Fail-closed directory readability check still rejects unreadable ancestor
    // directories of requested paths when >32 paths are supplied.
    let locked_bucket = fix.repo_dir.join("archive/1000-1999");
    fix.perms.set_mode(&locked_bucket, 0o000, 0o755);
    let err = status_and_index_audit(&fix.opened, true, Some(&sub_refs)).unwrap_err();
    fix.perms.restore_now(&locked_bucket);
    assert!(
        err.contains("inspect worktree directories"),
        "expected fail-closed dir check error, got: {err}"
    );
}

#[test]
fn status_and_index_audit_broad_dir_prefix_plus_root_pathspecs_discovers_nested_changes() {
    if skip_if_root(
        "status_and_index_audit_broad_dir_prefix_plus_root_pathspecs_discovers_nested_changes",
    ) {
        return;
    }
    let fix = setup_broad_pathspec_fixture();

    // Directory prefix + >32 root paths (matching `TaskStore::working_topics` shape):
    // selecting `archive/1000-1999` as a directory plus 35 root entries still
    // discovers nested changes under `archive/1000-1999` while excluding `storage/`.
    let mut topics_owned: Vec<String> = (1..=25).map(|i| format!("TASKS-{i:03} Root.md")).collect();
    topics_owned.extend((26..=36).map(|i| format!("TASKS-{i:03} Missing.md")));
    topics_owned.push("archive/1000-1999".to_string());
    assert!(topics_owned.len() > 32);
    let topics_refs: Vec<&str> = topics_owned.iter().map(String::as_str).collect();
    let (topics_changes, _) =
        status_and_index_audit(&fix.opened, true, Some(&topics_refs)).unwrap();
    let topics_map: BTreeMap<_, _> = topics_changes
        .iter()
        .map(|c| (c.path.as_str(), c.status))
        .collect();
    assert_eq!(topics_map.len(), 5, "got: {topics_changes:?}");
    assert_ne!(topics_map["TASKS-001 Root.md"] & STATUS_WT_MODIFIED, 0);
    assert_ne!(topics_map["TASKS-002 Root.md"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(
        topics_map["archive/1000-1999/TASKS-001 ArchB.md"] & STATUS_WT_MODIFIED,
        0
    );
    assert_ne!(
        topics_map["archive/1000-1999/TASKS-999 NewArchB.md"] & STATUS_WT_NEW,
        0
    );
    assert_ne!(
        topics_map["archive/1000-1999/TASKS-998.ign"] & STATUS_IGNORED,
        0
    );
}

struct IgnorecaseAncestorFixture {
    // Drop `perms` before `tmp` so permissions are restored before TempDir cleanup.
    perms: PermissionsGuard,
    opened: OpenedRepository,
    repo: PathBuf,
    archive_dir: PathBuf,
    sub_dir: PathBuf,
    broad_owned: Vec<String>,
    tmp: TempDir,
}

fn setup_ignorecase_ancestor_fixture(test_name: &str) -> IgnorecaseAncestorFixture {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo, false);
    run_git(&repo, &["config", "core.ignorecase", "true"]);
    commit_files(&repo, &[("README.md", "base\n")], "init");

    // Untracked differently-cased ancestor directories on disk (`Archive/Sub`)
    // when literal_paths asks for `archive/sub/TASKS-1.md`.
    let archive_dir = repo.join("Archive");
    let sub_dir = archive_dir.join("Sub");
    fs::create_dir_all(&sub_dir).unwrap();
    fs::write(sub_dir.join("TASKS-1.md"), "# Task 1\n").unwrap();

    // Unrelated directory containing both a FIFO `.gitignore` and an unreadable
    // subdirectory must remain untouched throughout scoped checks.
    let storage_locked = repo.join("Storage/locked");
    fs::create_dir_all(&storage_locked).unwrap();
    make_fifo(&repo.join("Storage/.gitignore"));
    if !skip_if_root(&format!("unrelated Storage/locked setup in {test_name}")) {
        perms.set_mode(&storage_locked, 0o000, 0o755);
    }

    let opened = open_default(&repo);
    let mut broad_owned: Vec<String> = (1..=35).map(|i| format!("TASKS-{i:03}.md")).collect();
    broad_owned.push("archive/sub/TASKS-1.md".to_string());

    IgnorecaseAncestorFixture {
        perms,
        opened,
        repo,
        archive_dir,
        sub_dir,
        broad_owned,
        tmp,
    }
}

#[test]
fn ignorecase_case_variant_ancestors_reject_fifo_and_oversized_rules() {
    let fix = setup_ignorecase_ancestor_fixture(
        "ignorecase_case_variant_ancestors_reject_fifo_and_oversized_rules",
    );
    let index = fix.opened.repo.open_index().unwrap();
    let broad_refs: Vec<&str> = fix.broad_owned.iter().map(String::as_str).collect();

    // FIFO and oversized `.gitignore` / `.gitattributes` in differently-cased
    // ancestor directories (`Archive/` and `Archive/Sub/`) must fail closed
    // immediately without blocking for both small and broad (>32) literal_paths.
    for target_dir in [&fix.archive_dir, &fix.sub_dir] {
        for rule_name in [".gitignore", ".gitattributes"] {
            let rule_path = target_dir.join(rule_name);

            make_fifo(&rule_path);
            for include_ignored in [false, true] {
                let path_err = check_readable_path_directories(
                    &fix.opened,
                    &index,
                    &["archive/sub/TASKS-1.md"],
                    include_ignored,
                    true,
                )
                .unwrap_err();
                assert!(
                    path_err.contains("non-regular")
                        && path_err.contains(rule_name)
                        && path_err.contains("Archive"),
                    "expected non-regular error naming Archive/{rule_name}, got: {path_err}"
                );

                let scoped_err = status_and_index_audit(
                    &fix.opened,
                    include_ignored,
                    Some(&["archive/sub/TASKS-1.md"]),
                )
                .unwrap_err();
                assert!(
                    scoped_err.contains("non-regular")
                        && scoped_err.contains(rule_name)
                        && scoped_err.contains("Archive"),
                    "expected scoped status error naming Archive/{rule_name}, got: {scoped_err}"
                );
            }
            let broad_err =
                status_and_index_audit(&fix.opened, false, Some(&broad_refs)).unwrap_err();
            assert!(
                broad_err.contains("non-regular")
                    && broad_err.contains(rule_name)
                    && broad_err.contains("Archive"),
                "expected broad status error naming Archive/{rule_name}, got: {broad_err}"
            );
            fs::remove_file(&rule_path).unwrap();

            fs::File::create(&rule_path)
                .unwrap()
                .set_len(MAX_CONFIG_BYTES + 1)
                .unwrap();
            let path_big = check_readable_path_directories(
                &fix.opened,
                &index,
                &["archive/sub/TASKS-1.md"],
                false,
                true,
            )
            .unwrap_err();
            assert!(
                path_big.contains("oversized")
                    && path_big.contains(rule_name)
                    && path_big.contains("Archive"),
                "expected oversized error naming Archive/{rule_name}, got: {path_big}"
            );
            let scoped_big =
                status_and_index_audit(&fix.opened, false, Some(&["archive/sub/TASKS-1.md"]))
                    .unwrap_err();
            assert!(
                scoped_big.contains("oversized")
                    && scoped_big.contains(rule_name)
                    && scoped_big.contains("Archive"),
                "expected scoped oversized error naming Archive/{rule_name}, got: {scoped_big}"
            );
            let broad_big =
                status_and_index_audit(&fix.opened, false, Some(&broad_refs)).unwrap_err();
            assert!(
                broad_big.contains("oversized")
                    && broad_big.contains(rule_name)
                    && broad_big.contains("Archive"),
                "expected broad oversized error naming Archive/{rule_name}, got: {broad_big}"
            );
            fs::remove_file(&rule_path).unwrap();
        }
    }
}

#[test]
fn ignorecase_case_variant_ancestors_fail_closed_on_unreadable_subdirs() {
    if skip_if_root("ignorecase_case_variant_ancestors_fail_closed_on_unreadable_subdirs") {
        return;
    }
    let mut fix = setup_ignorecase_ancestor_fixture(
        "ignorecase_case_variant_ancestors_fail_closed_on_unreadable_subdirs",
    );
    let index = fix.opened.repo.open_index().unwrap();
    let broad_refs: Vec<&str> = fix.broad_owned.iter().map(String::as_str).collect();

    // Unreadable and non-traversable differently-cased subdirectories must
    // fail closed for both descendant requests (`archive/sub/TASKS-1.md`) and
    // target directory walks (`archive` and `archive/sub`).
    for mode in [0o000, 0o444] {
        fix.perms.set_mode(&fix.sub_dir, mode, 0o755);
        for paths in [
            &["archive/sub/TASKS-1.md"][..],
            &["archive/sub"][..],
            &["archive"][..],
            &broad_refs[..],
        ] {
            let path_err = check_readable_path_directories(&fix.opened, &index, paths, false, true)
                .unwrap_err();
            assert!(
                path_err.contains("inspect worktree directories") && path_err.contains("Archive"),
                "expected fail-closed dir error for {paths:?} (mode {mode:o}), got: {path_err}"
            );
            let status_err = status_and_index_audit(&fix.opened, false, Some(paths)).unwrap_err();
            assert!(
                status_err.contains("inspect worktree directories")
                    && status_err.contains("Archive"),
                "expected fail-closed status error for {paths:?} (mode {mode:o}), got: {status_err}"
            );
        }
        fix.perms.restore_now(&fix.sub_dir);
    }
}

#[test]
fn ignorecase_clean_scoped_status_ignores_unrelated_dir_traps() {
    let fix = setup_ignorecase_ancestor_fixture(
        "ignorecase_clean_scoped_status_ignores_unrelated_dir_traps",
    );
    let broad_refs: Vec<&str> = fix.broad_owned.iter().map(String::as_str).collect();

    // Clean scoped status succeeds while unrelated `Storage/` traps remain in place.
    status_and_index_audit(&fix.opened, false, Some(&["archive/sub/TASKS-1.md"]))
        .expect("clean scoped check should ignore unrelated Storage/ traps");
    status_and_index_audit(&fix.opened, false, Some(&broad_refs))
        .expect("clean broad scoped check should ignore unrelated Storage/ traps");
}

#[test]
fn ignorecase_numeric_intermediate_dirs_and_symlink_ancestors() {
    let mut fix = setup_ignorecase_ancestor_fixture(
        "ignorecase_numeric_intermediate_dirs_and_symlink_ancestors",
    );

    // Non-ASCII-letter intermediate directories (exact-stat fast path inside
    // the case-folded walk) and symlinked case-variant ancestors.
    let numeric_sub = fix.archive_dir.join("0000-0999/Sub");
    fs::create_dir_all(&numeric_sub).unwrap();
    let numeric_fifo = fix.archive_dir.join("0000-0999/.gitignore");
    make_fifo(&numeric_fifo);
    let numeric_err = status_and_index_audit(
        &fix.opened,
        false,
        Some(&["archive/0000-0999/sub/TASKS-2.md"]),
    )
    .unwrap_err();
    assert!(
        numeric_err.contains("non-regular")
            && numeric_err.contains(".gitignore")
            && numeric_err.contains("0000-0999"),
        "expected FIFO error under numeric intermediate dir, got: {numeric_err}"
    );
    fs::remove_file(&numeric_fifo).unwrap();

    let outside_locked = fix.tmp.path().join("outside-locked");
    fs::create_dir(&outside_locked).unwrap();
    if !skip_if_root(
        "symlink target setup in ignorecase_numeric_intermediate_dirs_and_symlink_ancestors",
    ) {
        fix.perms.set_mode(&outside_locked, 0o000, 0o755);
    }
    let sym_archive = fix.repo.join("SymArchive");
    symlink(&outside_locked, &sym_archive).unwrap();
    status_and_index_audit(&fix.opened, true, Some(&["symarchive/TASKS-1.md"]))
        .expect("symlinked case-variant ancestor must not be followed");
    fs::remove_file(&sym_archive).unwrap();
}

#[test]
fn ignorecase_case_sensitive_fs_exact_case_skip_and_coexisting_entries() {
    let fix = setup_ignorecase_ancestor_fixture(
        "ignorecase_case_sensitive_fs_exact_case_skip_and_coexisting_entries",
    );
    let index = fix.opened.repo.open_index().unwrap();

    // Case-sensitive filesystem checks:
    // - `ignore_case = false` preserves exact-case skipping of `Archive/`.
    // - Coexisting exact-case `archive/` (or regular file `archive`) alongside
    //   differently-cased `Archive/` still preflights `Archive/` under
    //   `core.ignorecase = true`.
    let is_case_sensitive = fs::symlink_metadata(fix.repo.join("archive")).is_err();
    if !is_case_sensitive {
        return;
    }

    let archive_fifo = fix.archive_dir.join(".gitignore");
    make_fifo(&archive_fifo);
    check_readable_path_directories(
        &fix.opened,
        &index,
        &["archive/sub/TASKS-1.md"],
        false,
        false,
    )
    .expect("ignore_case = false must not probe differently-cased Archive/");

    // Coexisting clean exact-case directory `archive/sub` alongside `Archive/.gitignore` FIFO.
    fs::create_dir_all(fix.repo.join("archive/sub")).unwrap();
    let coexisting_dir_err =
        status_and_index_audit(&fix.opened, false, Some(&["archive/sub/TASKS-1.md"])).unwrap_err();
    assert!(
        coexisting_dir_err.contains("non-regular")
            && coexisting_dir_err.contains(".gitignore")
            && coexisting_dir_err.contains("Archive"),
        "expected coexisting Archive/.gitignore FIFO to fail closed, got: {coexisting_dir_err}"
    );
    fs::remove_dir_all(fix.repo.join("archive")).unwrap();

    // Coexisting exact-case regular file `archive` alongside `Archive/.gitignore` FIFO.
    fs::write(fix.repo.join("archive"), "not a dir\n").unwrap();
    let coexisting_file_err =
        status_and_index_audit(&fix.opened, false, Some(&["archive/sub/TASKS-1.md"])).unwrap_err();
    assert!(
        coexisting_file_err.contains("non-regular")
            && coexisting_file_err.contains(".gitignore")
            && coexisting_file_err.contains("Archive"),
        "expected Archive/.gitignore FIFO alongside file `archive` to fail closed, got: {coexisting_file_err}"
    );
    fs::remove_file(fix.repo.join("archive")).unwrap();
    fs::remove_file(&archive_fifo).unwrap();
}

#[test]
fn remove_worktree_rejects_symlinked_commondir_worktrees_and_admin_dir() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(&repo_dir, &[("README.md", "hello\n")], "initial");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // 1. Symlinked worktree admin directory `<commondir>/worktrees/<name>` must
    //    fail closed and leave both the worktree and the external target intact.
    let wt_admin_sym = tmp.path().join("wt-admin-sym");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "wt-admin-sym",
            wt_admin_sym.to_str().unwrap(),
            "main",
        ],
    );
    let wt_opened = open_fail_closed(&wt_admin_sym, &env, &OpenHooks::default()).unwrap();
    let wt_head = read_head(&wt_opened).unwrap();
    let wt_expected = ExpectedWorktreePaths {
        git_dir: wt_opened.git_dir.clone(),
        common_dir: wt_opened.common_dir.clone(),
        work_dir: wt_admin_sym.clone(),
    };

    let admin_path = opened.common_dir.join("worktrees/wt-admin-sym");
    let outside_admin = tmp.path().join("outside-admin");
    fs::rename(&admin_path, &outside_admin).unwrap();
    fs::write(outside_admin.join("sentinel.txt"), "keep-admin\n").unwrap();
    symlink(&outside_admin, &admin_path).unwrap();

    let err = remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-admin-sym",
        &wt_expected,
        &wt_head,
        true,
        Some(&repo_dir),
    )
    .unwrap_err();
    assert!(
        err.contains("invalid") || err.contains("not a real directory"),
        "expected symlinked worktree admin directory rejection, got: {err}"
    );
    assert!(wt_admin_sym.join("README.md").exists());
    assert!(outside_admin.join("sentinel.txt").exists());
    assert!(
        fs::symlink_metadata(&admin_path)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Restore the real admin directory so we can test symlinked `<commondir>/worktrees`.
    fs::remove_file(&admin_path).unwrap();
    fs::remove_file(outside_admin.join("sentinel.txt")).unwrap();
    fs::rename(&outside_admin, &admin_path).unwrap();

    // 2. Symlinked `<commondir>/worktrees` directory must fail closed and leave
    //    both the worktree and the external worktrees target intact.
    let worktrees_path = opened.common_dir.join("worktrees");
    let outside_worktrees = tmp.path().join("outside-worktrees");
    fs::rename(&worktrees_path, &outside_worktrees).unwrap();
    fs::write(outside_worktrees.join("sentinel.txt"), "keep-worktrees\n").unwrap();
    symlink(&outside_worktrees, &worktrees_path).unwrap();

    let err = remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-admin-sym",
        &wt_expected,
        &wt_head,
        true,
        Some(&repo_dir),
    )
    .unwrap_err();
    assert!(
        err.contains("not a real directory"),
        "expected symlinked <commondir>/worktrees rejection, got: {err}"
    );
    assert!(wt_admin_sym.join("README.md").exists());
    assert!(outside_worktrees.join("sentinel.txt").exists());
    assert!(
        fs::symlink_metadata(&worktrees_path)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // Restore real `<commondir>/worktrees` and verify canonicalized removal works
    // through a symlinked ancestor while rejecting a leaf symlink at `expected.work_dir`.
    fs::remove_file(&worktrees_path).unwrap();
    fs::remove_file(outside_worktrees.join("sentinel.txt")).unwrap();
    fs::rename(&outside_worktrees, &worktrees_path).unwrap();

    let real_parent = tmp.path().join("real-parent");
    fs::create_dir(&real_parent).unwrap();
    let sym_parent = tmp.path().join("sym-parent");
    symlink(&real_parent, &sym_parent).unwrap();

    let wt_via_sym_parent = real_parent.join("wt-canon");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "wt-canon",
            wt_via_sym_parent.to_str().unwrap(),
            "main",
        ],
    );
    let wt_canon_opened =
        open_fail_closed(&wt_via_sym_parent, &env, &OpenHooks::default()).unwrap();
    let wt_canon_head = read_head(&wt_canon_opened).unwrap();

    // 3. Leaf symlink as `expected.work_dir` must be rejected without deleting the target.
    let wt_leaf_link = tmp.path().join("wt-leaf-link");
    symlink(&wt_via_sym_parent, &wt_leaf_link).unwrap();
    let leaf_expected = ExpectedWorktreePaths {
        git_dir: wt_canon_opened.git_dir.clone(),
        common_dir: wt_canon_opened.common_dir.clone(),
        work_dir: wt_leaf_link.clone(),
    };
    let err = remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-canon",
        &leaf_expected,
        &wt_canon_head,
        true,
        Some(&repo_dir),
    )
    .unwrap_err();
    assert!(
        err.contains("not a real directory"),
        "expected leaf symlink work_dir rejection, got: {err}"
    );
    assert!(wt_via_sym_parent.join("README.md").exists());
    assert!(
        fs::symlink_metadata(&wt_leaf_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // 4. Intermediate symlink in `expected.work_dir` resolves to canonical `want_path`,
    //    removes the worktree and its admin directory, and leaves the parent symlink intact.
    let via_parent_expected = ExpectedWorktreePaths {
        git_dir: wt_canon_opened.git_dir.clone(),
        common_dir: wt_canon_opened.common_dir.clone(),
        work_dir: sym_parent.join("wt-canon"),
    };
    remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-canon",
        &via_parent_expected,
        &wt_canon_head,
        true,
        Some(&repo_dir),
    )
    .expect("canonicalized removal through symlinked ancestor should succeed");
    assert!(!wt_via_sym_parent.exists());
    assert!(!opened.common_dir.join("worktrees/wt-canon").exists());
    assert!(
        fs::symlink_metadata(&sym_parent)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn remove_worktree_rejects_trailing_slash_leaf_symlink_and_retargeted_ancestor() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(&repo_dir, &[("README.md", "hello\n")], "initial");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    let real_parent = tmp.path().join("real-parent");
    let other_parent = tmp.path().join("other-parent");
    fs::create_dir(&real_parent).unwrap();
    fs::create_dir(&other_parent).unwrap();

    let wt_real = real_parent.join("wt-bound");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "wt-bound",
            wt_real.to_str().unwrap(),
            "main",
        ],
    );
    let wt_opened = open_fail_closed(&wt_real, &env, &OpenHooks::default()).unwrap();
    let wt_head = read_head(&wt_opened).unwrap();

    // 1. Leaf symlink with a trailing slash must still fail closed as non-directory
    //    without deleting the symlink or its target checkout.
    let wt_leaf_link = tmp.path().join("wt-leaf-slash");
    symlink(&wt_real, &wt_leaf_link).unwrap();
    let slash_expected = ExpectedWorktreePaths {
        git_dir: wt_opened.git_dir.clone(),
        common_dir: wt_opened.common_dir.clone(),
        work_dir: PathBuf::from(format!("{}/", wt_leaf_link.display())),
    };
    let err = remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-bound",
        &slash_expected,
        &wt_head,
        true,
        Some(&repo_dir),
    )
    .unwrap_err();
    assert!(
        err.contains("not a real directory"),
        "expected trailing-slash leaf symlink rejection, got: {err}"
    );
    assert!(wt_real.join("README.md").exists());
    assert!(
        fs::symlink_metadata(&wt_leaf_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // 2. Retargeted symlinked ancestor pointing at a different directory (even with
    //    a matching `.git` pointer) must be rejected and preserve both directories
    //    and the worktree admin directory.
    let decoy_wt = other_parent.join("wt-bound");
    fs::create_dir(&decoy_wt).unwrap();
    fs::copy(wt_real.join(".git"), decoy_wt.join(".git")).unwrap();
    fs::write(decoy_wt.join("sentinel.txt"), "keep-decoy\n").unwrap();
    let sym_parent = tmp.path().join("sym-parent");
    symlink(&other_parent, &sym_parent).unwrap();
    let retargeted_expected = ExpectedWorktreePaths {
        git_dir: wt_opened.git_dir.clone(),
        common_dir: wt_opened.common_dir.clone(),
        work_dir: sym_parent.join("wt-bound"),
    };
    let err = remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-bound",
        &retargeted_expected,
        &wt_head,
        true,
        Some(&repo_dir),
    )
    .unwrap_err();
    assert!(
        err.contains("registration path changed"),
        "expected retargeted ancestor rejection, got: {err}"
    );
    assert!(wt_real.join("README.md").exists());
    assert!(decoy_wt.join("sentinel.txt").exists());
    assert!(opened.common_dir.join("worktrees/wt-bound").exists());
}

#[test]
fn status_consumes_preflighted_info_rules_without_second_pathname_read() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);
    let env = clean_env(&home);

    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    let info_exclude = info_dir.join("exclude");
    let info_attributes = info_dir.join("attributes");
    fs::write(
        &info_exclude,
        "!from-global.txt\n/anchored.tmp\nsub/nested.tmp\n",
    )
    .unwrap();
    fs::write(&info_attributes, "*.crlf text eol=crlf\n").unwrap();

    // Commit `hello.crlf` with CRLF on disk so Git stores the cleaned LF blob while
    // recording the CRLF worktree stat size; then replace its inode so status must
    // re-run `gix-filter` cleaning using `info/attributes`.
    commit_files(
        &repo_dir,
        &[
            ("hello.crlf", "one\r\ntwo\r\n"),
            ("sub/tracked.txt", "ok\n"),
            (".gitignore", "!sub/nested.tmp\n"),
        ],
        "seed files",
    );

    let global_excludes = tmp.path().join("global.ignore");
    fs::write(&global_excludes, "*.global\nfrom-global.txt\n").unwrap();
    let mut cfg = fs::read_to_string(repo_dir.join(".git/config")).unwrap();
    cfg.push_str(&format!(
        "\n[core]\n\texcludesFile = {}\n",
        global_excludes.display()
    ));
    fs::write(repo_dir.join(".git/config"), cfg).unwrap();

    // Worktree files exercising precedence, root anchoring, and CRLF cleaning.
    fs::remove_file(repo_dir.join("hello.crlf")).unwrap();
    fs::write(repo_dir.join("hello.crlf"), "one\r\ntwo\r\n").unwrap();
    fs::write(
        repo_dir.join("foo.global"),
        "ignored by core.excludesFile\n",
    )
    .unwrap();
    fs::write(
        repo_dir.join("from-global.txt"),
        "negated by info/exclude\n",
    )
    .unwrap();
    fs::write(repo_dir.join("anchored.tmp"), "ignored at root\n").unwrap();
    fs::write(
        repo_dir.join("sub/anchored.tmp"),
        "untracked because /anchored.tmp is root-anchored\n",
    )
    .unwrap();
    fs::write(repo_dir.join("sub/nested.tmp"), "negated by .gitignore\n").unwrap();

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // Swap info/{exclude,attributes} to FIFO / symlink-to-FIFO and remove
    // core.excludesFile AFTER open. Any second pathname read would block or fail.
    let trap_fifo = tmp.path().join("trap.fifo");
    make_fifo(&trap_fifo);
    fs::remove_file(&info_exclude).unwrap();
    make_fifo(&info_exclude);
    fs::remove_file(&info_attributes).unwrap();
    symlink(&trap_fifo, &info_attributes).unwrap();
    fs::remove_file(&global_excludes).unwrap();

    let (changes, _) = status_and_index_audit(&opened, false, None).unwrap();
    let paths: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["from-global.txt", "sub/anchored.tmp", "sub/nested.tmp"],
        "full status must consume preflighted rules without rereading disk: {changes:?}"
    );

    let (scoped, _) = status_and_index_audit(
        &opened,
        false,
        Some(&[
            "hello.crlf",
            "foo.global",
            "from-global.txt",
            "anchored.tmp",
            "sub/anchored.tmp",
            "sub/nested.tmp",
        ]),
    )
    .unwrap();
    let scoped_paths: Vec<&str> = scoped.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(
        scoped_paths,
        vec!["from-global.txt", "sub/anchored.tmp", "sub/nested.tmp"],
        "scoped status must match preflighted rules without rereading disk: {scoped:?}"
    );

    // Also exercise the broad-pathspec dirwalk path (>32 literal paths) with the
    // swapped FIFO `info/exclude` still in place.
    let mut broad_owned: Vec<String> = vec![
        "hello.crlf".into(),
        "foo.global".into(),
        "from-global.txt".into(),
        "anchored.tmp".into(),
        "sub/anchored.tmp".into(),
        "sub/nested.tmp".into(),
    ];
    for i in 0..30 {
        broad_owned.push(format!("missing-{i:02}.txt"));
    }
    let broad_refs: Vec<&str> = broad_owned.iter().map(String::as_str).collect();
    let (broad, _) = status_and_index_audit(&opened, false, Some(&broad_refs)).unwrap();
    let broad_paths: Vec<&str> = broad.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(
        broad_paths,
        vec!["from-global.txt", "sub/anchored.tmp", "sub/nested.tmp"],
        "broad-pathspec status dirwalk must consume preflighted info/exclude without rereading disk: {broad:?}"
    );
}

#[test]
fn status_refuses_preflighted_info_attributes_external_filter_and_allows_absent_info_dir() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);
    let env = clean_env(&home);

    commit_files(&repo_dir, &[("secret.dat", "payload\n")], "seed file");

    // 1. Optional absence: missing `.git/info` directory succeeds cleanly.
    let info_dir = repo_dir.join(".git/info");
    if info_dir.exists() {
        fs::remove_dir_all(&info_dir).unwrap();
    }
    let opened_absent = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let (clean, _) = status_and_index_audit(&opened_absent, false, None).unwrap();
    assert!(
        clean.is_empty(),
        "expected clean status without info dir, got: {clean:?}"
    );

    // 2. External clean filter assigned via `info/attributes` is still refused even
    //    if `info/attributes` is swapped to a FIFO after `open_fail_closed`.
    let mut cfg = fs::read_to_string(repo_dir.join(".git/config")).unwrap();
    cfg.push_str("\n[filter \"ext\"]\n\tclean = cat\n");
    fs::write(repo_dir.join(".git/config"), cfg).unwrap();
    fs::create_dir_all(&info_dir).unwrap();
    let info_attributes = info_dir.join("attributes");
    fs::write(&info_attributes, "*.dat filter=ext\n").unwrap();

    let opened_ext = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    fs::remove_file(&info_attributes).unwrap();
    make_fifo(&info_attributes);

    let err = status_and_index_audit(&opened_ext, false, None).unwrap_err();
    assert!(
        err.contains("external filter") && err.contains("ext"),
        "expected external filter refusal from preflighted info/attributes, got: {err}"
    );
}

#[test]
fn status_and_index_audit_mandatory_untracked_overrides_show_untracked_files_no() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);
    commit_files(
        &repo_dir,
        &[(".gitignore", "*.ign\n"), ("tracked.txt", "before\n")],
        "seed tracked and ignore rules",
    );
    run_git(&repo_dir, &["config", "status.showUntrackedFiles", "no"]);

    fs::write(repo_dir.join("tracked.txt"), "after\n").unwrap();
    fs::write(repo_dir.join("keep.txt"), "untracked\n").unwrap();
    fs::create_dir_all(repo_dir.join("sub_untracked")).unwrap();
    fs::write(repo_dir.join("sub_untracked/nested.txt"), "nested\n").unwrap();
    fs::write(repo_dir.join("skip.ign"), "ignored\n").unwrap();

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // 1. User-facing display helper still respects status.showUntrackedFiles=no.
    let (display_no_ign, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert_eq!(display_no_ign.len(), 1, "got: {display_no_ign:?}");
    assert_eq!(display_no_ign[0].path, "tracked.txt");
    assert_ne!(display_no_ign[0].status & STATUS_WT_MODIFIED, 0);

    let (display_with_ign, _) = status_and_index_audit(&opened, true, None).unwrap();
    assert_eq!(display_with_ign.len(), 1, "got: {display_with_ign:?}");
    assert_eq!(display_with_ign[0].path, "tracked.txt");

    // 2. Mandatory untracked scan reports untracked files while preserving include_ignored.
    let (safety_no_ign, _) =
        status_and_index_audit_mandatory_untracked(&opened, false, None).unwrap();
    let by_no_ign: BTreeMap<String, u32> = safety_no_ign
        .into_iter()
        .map(|c| (c.path, c.status))
        .collect();
    assert_ne!(
        by_no_ign.get("tracked.txt").copied().unwrap_or(0) & STATUS_WT_MODIFIED,
        0
    );
    assert_ne!(
        by_no_ign.get("keep.txt").copied().unwrap_or(0) & STATUS_WT_NEW,
        0
    );
    assert_ne!(
        by_no_ign.get("sub_untracked/").copied().unwrap_or(0) & STATUS_WT_NEW,
        0
    );
    assert!(
        !by_no_ign.contains_key("skip.ign"),
        "include_ignored=false must omit ignored files: {by_no_ign:?}"
    );

    let (safety_with_ign, _) =
        status_and_index_audit_mandatory_untracked(&opened, true, None).unwrap();
    let by_with_ign: BTreeMap<String, u32> = safety_with_ign
        .into_iter()
        .map(|c| (c.path, c.status))
        .collect();
    assert_ne!(
        by_with_ign.get("keep.txt").copied().unwrap_or(0) & STATUS_WT_NEW,
        0
    );
    assert_ne!(
        by_with_ign.get("sub_untracked/").copied().unwrap_or(0) & STATUS_WT_NEW,
        0
    );
    assert_ne!(
        by_with_ign.get("skip.ign").copied().unwrap_or(0) & STATUS_IGNORED,
        0
    );

    // 3. Narrow literal-path scoping preserves scope and ignored policy.
    let (narrow_no_ign, _) =
        status_and_index_audit_mandatory_untracked(&opened, false, Some(&["keep.txt", "skip.ign"]))
            .unwrap();
    let narrow_no_ign_paths: Vec<&str> = narrow_no_ign.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(narrow_no_ign_paths, vec!["keep.txt"]);

    let (narrow_with_ign, _) =
        status_and_index_audit_mandatory_untracked(&opened, true, Some(&["keep.txt", "skip.ign"]))
            .unwrap();
    let narrow_with_ign_paths: Vec<&str> =
        narrow_with_ign.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(narrow_with_ign_paths, vec!["keep.txt", "skip.ign"]);

    // 4. Broad literal-path scoping (> BROAD_PATHSPEC_THRESHOLD) also runs dirwalk.
    let mut broad_owned: Vec<String> =
        vec!["keep.txt".into(), "skip.ign".into(), "sub_untracked".into()];
    for i in 0..70 {
        broad_owned.push(format!("missing-{i:02}.txt"));
    }
    let broad_refs: Vec<&str> = broad_owned.iter().map(String::as_str).collect();
    let (broad_no_ign, _) =
        status_and_index_audit_mandatory_untracked(&opened, false, Some(&broad_refs)).unwrap();
    let broad_no_ign_paths: Vec<&str> = broad_no_ign.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(
        broad_no_ign_paths,
        vec!["keep.txt", "sub_untracked/nested.txt"]
    );

    let (broad_with_ign, _) =
        status_and_index_audit_mandatory_untracked(&opened, true, Some(&broad_refs)).unwrap();
    let broad_with_ign_paths: Vec<&str> = broad_with_ign.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(
        broad_with_ign_paths,
        vec!["keep.txt", "skip.ign", "sub_untracked/nested.txt"]
    );
}

#[test]
fn remove_worktree_refuses_ordinary_untracked_and_honors_discard_ignored_under_show_untracked_files_no()
 {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);
    commit_files(&repo_dir, &[(".gitignore", "*.ign\n")], "add gitignore");
    run_git(&repo_dir, &["config", "status.showUntrackedFiles", "no"]);

    let wt_dir = tmp.path().join("wt-untracked");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "feature-u",
            wt_dir.to_str().unwrap(),
            "HEAD",
        ],
    );
    let untracked = wt_dir.join("precious.txt");
    let ignored = wt_dir.join("cache.ign");
    fs::write(&untracked, "keep\n").unwrap();
    fs::write(&ignored, "discardable\n").unwrap();

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let wt_opened = open_fail_closed(&wt_dir, &env, &OpenHooks::default()).unwrap();
    let head = read_head(&wt_opened).unwrap();
    let exp = ExpectedWorktreePaths {
        git_dir: wt_opened.git_dir.clone(),
        common_dir: wt_opened.common_dir.clone(),
        work_dir: wt_dir.clone(),
    };

    // Ordinary untracked file blocks removal even when discard_ignored=true.
    let err = remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-untracked",
        &exp,
        &head,
        true,
        Some(tmp.path()),
    )
    .unwrap_err();
    assert!(
        err.contains("untracked") && err.contains("precious.txt"),
        "expected untracked refusal under showUntrackedFiles=no, got: {err}"
    );
    assert_eq!(fs::read_to_string(&untracked).unwrap(), "keep\n");

    // Once only the ignored file remains, discard_ignored=false refuses and discard_ignored=true succeeds.
    fs::remove_file(&untracked).unwrap();
    let err_ign = remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-untracked",
        &exp,
        &head,
        false,
        Some(tmp.path()),
    )
    .unwrap_err();
    assert!(
        err_ign.contains("ignored") && err_ign.contains("cache.ign"),
        "expected ignored refusal when discard_ignored=false, got: {err_ign}"
    );
    assert!(wt_dir.exists());

    remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-untracked",
        &exp,
        &head,
        true,
        Some(tmp.path()),
    )
    .unwrap();
    assert!(!wt_dir.exists());
}

#[test]
fn scoped_status_ignores_unrelated_unreadable_dir_with_tracked_gitattributes_and_info_attributes() {
    if skip_if_root(
        "scoped_status_ignores_unrelated_unreadable_dir_with_tracked_gitattributes_and_info_attributes",
    ) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let (repo_dir, home) = init_basic_repo(&tmp);
    let env = clean_env(&home);

    // `info/attributes` overrides nested `sub/.gitattributes` (`-text`) with `text eol=crlf`.
    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    let info_attributes = info_dir.join("attributes");
    fs::write(&info_attributes, "*.crlf text eol=crlf\n").unwrap();

    // Commit a nested target file under `sub/` with a conflicting `sub/.gitattributes`,
    // plus an unrelated tracked `unrelated/.gitattributes` file in another directory.
    commit_files(
        &repo_dir,
        &[
            ("sub/.gitattributes", "*.crlf -text\n"),
            ("sub/tracked.crlf", "one\r\ntwo\r\n"),
            ("unrelated/.gitattributes", "*.txt custom=1\n"),
            ("unrelated/other.txt", "hello\n"),
        ],
        "seed nested and unrelated gitattributes",
    );

    // Verify Git's own precedence: `info/attributes` beats `sub/.gitattributes`.
    let check_attr = run_git(
        &repo_dir,
        &["check-attr", "text", "eol", "--", "sub/tracked.crlf"],
    );
    assert!(
        check_attr.contains("text: set") && check_attr.contains("eol: crlf"),
        "expected git check-attr to give info/attributes precedence over sub/.gitattributes: {check_attr}"
    );

    // Replace `sub/tracked.crlf` inode with CRLF content so status must re-run
    // `gix-filter` cleaning using `info/attributes` overriding `sub/.gitattributes`.
    fs::remove_file(repo_dir.join("sub/tracked.crlf")).unwrap();
    fs::write(repo_dir.join("sub/tracked.crlf"), "one\r\ntwo\r\n").unwrap();

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // Swap `info/attributes` to a FIFO after open (zero second pathname read)
    // and lock down `unrelated/` so any eager scan of tracked `.gitattributes` aborts.
    fs::remove_file(&info_attributes).unwrap();
    make_fifo(&info_attributes);
    let unrelated_dir = repo_dir.join("unrelated");
    perms.set_mode(&unrelated_dir, 0o000, 0o755);

    // Non-root scoped status on `sub/tracked.crlf` must succeed and see clean status.
    let (scoped, _) = status_and_index_audit(&opened, false, Some(&["sub/tracked.crlf"]))
        .expect("non-root scoped status must not eagerly open unrelated/.gitattributes");
    assert!(
        scoped.is_empty(),
        "expected clean status when info/attributes overrides sub/.gitattributes -text, got: {scoped:?}"
    );

    // Full unscoped status and scoped status targeting `unrelated/other.txt` must still fail closed.
    assert!(
        status_and_index_audit(&opened, false, None).is_err(),
        "full status must still fail closed on unreadable unrelated/"
    );
    assert!(
        status_and_index_audit(&opened, false, Some(&["unrelated/other.txt"])).is_err(),
        "scoped status targeting unrelated/other.txt must fail closed on unreadable unrelated/"
    );
}

#[test]
fn status_refuses_external_filter_assigned_by_info_attributes_over_nested_unset() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);
    let env = clean_env(&home);

    commit_files(
        &repo_dir,
        &[
            ("sub/.gitattributes", "*.dat -filter\n"),
            ("sub/secret.dat", "payload\n"),
        ],
        "seed nested -filter",
    );
    let mut cfg = fs::read_to_string(repo_dir.join(".git/config")).unwrap();
    cfg.push_str("\n[filter \"ext\"]\n\tclean = cat\n");
    fs::write(repo_dir.join(".git/config"), cfg).unwrap();

    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    let info_attributes = info_dir.join("attributes");
    fs::write(&info_attributes, "sub/*.dat filter=ext\n").unwrap();

    let check_attr = run_git(&repo_dir, &["check-attr", "filter", "--", "sub/secret.dat"]);
    assert!(
        check_attr.contains("filter: ext"),
        "expected git check-attr to report filter: ext, got: {check_attr}"
    );

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    fs::remove_file(&info_attributes).unwrap();
    make_fifo(&info_attributes);

    let err = status_and_index_audit(&opened, false, None).unwrap_err();
    assert!(
        err.contains("external filter") && err.contains("ext"),
        "expected external filter refusal when info/attributes overrides nested -filter, got: {err}"
    );
}
