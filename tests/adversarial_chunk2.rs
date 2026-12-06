use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use tasks::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use tasks::history::{
    HistoryRecordRequest, TOPIC_BLOB_CONFLICT_MARKER, TOPIC_BLOB_INVALID_UTF8,
    TOPIC_BLOB_TOPIC_HEADER, commit_info, history_paths_unsorted, history_record, history_records,
    scan_topic_blobs, tree_changes, tree_ticket_entries,
};
use tasks::inspect::{
    ExpectedWorktreePaths, STATUS_IGNORED, STATUS_INDEX_NEW, STATUS_WT_MODIFIED, STATUS_WT_NEW,
    describe_changes, read_head, reference_exact, remove_worktree, status_and_index_audit, tree_at,
};
use tasks::transactions::{
    RefTransaction, RefTxError, SignatureEnv, TreeEdit, branch_signatures, commit_buffer,
    edit_tree, extract_commit_signature, merge_would_keep_tree, resolve_signatures_from_records,
    validate_index_format_bytes, write_signed_commit,
};
use tasks::worktrees::{ActorSignature, add_attached_worktree};
use tempfile::TempDir;

fn clean_env() -> DiscoveryEnv {
    DiscoveryEnv {
        home: None,
        git_config_global: None,
        git_config_system: None,
        git_config_nosystem: true,
        git_config_parameters: None,
        git_config_count: None,
        git_config_entries: Vec::new(),
        git_ceiling_directories: None,
        git_discovery_across_filesystem: None,
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    run_git(dir, &["init", "-b", "main"]);
}

fn commit_files(dir: &Path, files: &[(&str, &str)], msg: &str) -> gix::ObjectId {
    for (rel, content) in files {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
    }
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "--allow-empty", "-m", msg]);
    gix::ObjectId::from_hex(run_git(dir, &["rev-parse", "HEAD"]).trim().as_bytes()).unwrap()
}

fn open_default(dir: &Path) -> OpenedRepository {
    open_fail_closed(dir, &clean_env(), &OpenHooks::default()).unwrap()
}

// ===========================================================================
// SLICE 4 TESTS: Exact-case refs, unreadable-dir fail-closed status,
// literal pathspecs, external clean filter refusal, safe RemoveWorktree.
// ===========================================================================

#[test]
fn test_reference_exact_case_sensitivity_loose_and_packed() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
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
fn test_status_unreadable_directory_fail_closed_and_ignored_skip() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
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
    fs::set_permissions(&secret_dir, fs::Permissions::from_mode(0o000)).unwrap();
    let opened = open_default(&repo_dir);
    let err = status_and_index_audit(&opened, false, None).unwrap_err();
    fs::set_permissions(&secret_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir(&secret_dir).unwrap();
    assert!(err.contains("inspect worktree directories"), "got: {err}");

    // 2. Unreadable IGNORED untracked directory -> skipped when include_ignored=false,
    //    rejected when include_ignored=true!
    let ign_dir = repo_dir.join("ignored-dir");
    fs::create_dir(&ign_dir).unwrap();
    fs::set_permissions(&ign_dir, fs::Permissions::from_mode(0o000)).unwrap();
    let (changes, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(
        changes.is_empty(),
        "expected clean status skipping ignored dir: {changes:?}"
    );
    let err_ign = status_and_index_audit(&opened, true, None).unwrap_err();
    fs::set_permissions(&ign_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir(&ign_dir).unwrap();
    assert!(
        err_ign.contains("inspect worktree directories"),
        "got: {err_ign}"
    );

    // 3. Unreadable TRACKED directory matching .gitignore -> MUST STILL fail closed!
    let tracked_dir = repo_dir.join("tracked-ignored");
    fs::set_permissions(&tracked_dir, fs::Permissions::from_mode(0o000)).unwrap();
    let err_tracked = status_and_index_audit(&opened, false, None).unwrap_err();
    fs::set_permissions(&tracked_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        err_tracked.contains("inspect worktree directories"),
        "got: {err_tracked}"
    );
}

#[test]
fn test_status_categories_literal_paths_and_external_clean_filter_refusal() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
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
fn test_remove_worktree_protects_locked_dirty_ignored_flagged_and_midop() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
    commit_files(
        &repo_dir,
        &[(".gitignore", "*.ign\n"), ("a.txt", "base\n")],
        "init",
    );
    run_git(&repo_dir, &["branch", "wt-branch"]);

    let wt_dir = tmp.path().join("linked-wt");
    let opened = open_default(&repo_dir);
    add_attached_worktree(
        &opened,
        &clean_env(),
        "wt-name",
        &wt_dir,
        "refs/heads/wt-branch",
    )
    .unwrap();

    let wt_opened = open_default(&wt_dir);
    let head = read_head(&wt_opened).unwrap();
    let expected = ExpectedWorktreePaths {
        git_dir: wt_opened.git_dir.clone(),
        common_dir: wt_opened.common_dir.clone(),
        work_dir: wt_dir.clone(),
    };

    // 1. Locked -> refused!
    fs::write(wt_opened.git_dir.join("locked"), "busy\n").unwrap();
    assert!(remove_worktree(&opened, &clean_env(), "wt-name", &expected, &head, false).is_err());
    fs::remove_file(wt_opened.git_dir.join("locked")).unwrap();

    // 2. Dirty file -> refused!
    fs::write(wt_dir.join("a.txt"), "modified\n").unwrap();
    let err =
        remove_worktree(&opened, &clean_env(), "wt-name", &expected, &head, false).unwrap_err();
    assert!(err.contains("unstaged"), "got: {err}");
    fs::write(wt_dir.join("a.txt"), "base\n").unwrap();

    // 3. ASSUME_VALID flag -> refused!
    run_git(&wt_dir, &["update-index", "--assume-unchanged", "a.txt"]);
    let err =
        remove_worktree(&opened, &clean_env(), "wt-name", &expected, &head, false).unwrap_err();
    assert!(err.contains("assume-unchanged"), "got: {err}");
    run_git(&wt_dir, &["update-index", "--no-assume-unchanged", "a.txt"]);

    // 4. MERGE_HEAD mid-operation marker -> refused!
    fs::write(
        wt_opened.git_dir.join("MERGE_HEAD"),
        "0000000000000000000000000000000000000000\n",
    )
    .unwrap();
    let err =
        remove_worktree(&opened, &clean_env(), "wt-name", &expected, &head, false).unwrap_err();
    assert!(err.contains("MERGE_HEAD"), "got: {err}");
    fs::remove_file(wt_opened.git_dir.join("MERGE_HEAD")).unwrap();

    // 5. Ignored file -> refused when discard_ignored=false, allowed when discard_ignored=true!
    fs::write(wt_dir.join("cache.ign"), "ignored-data\n").unwrap();
    let err =
        remove_worktree(&opened, &clean_env(), "wt-name", &expected, &head, false).unwrap_err();
    assert!(err.contains("ignored"), "got: {err}");
    assert!(wt_dir.exists());

    remove_worktree(&opened, &clean_env(), "wt-name", &expected, &head, true).unwrap();
    assert!(!wt_dir.exists());
    assert!(!repo_dir.join(".git/worktrees/wt-name").exists());
}

// ===========================================================================
// SLICE 5 TESTS: History walking, raw tree diffing, ticket record lookup,
// topic blob ODB scanner, shallow boundary rejection.
// ===========================================================================

#[test]
fn test_tree_changes_history_paths_records_and_topic_blobs() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);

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

// ===========================================================================
// SLICE 6 TESTS: Index format safety, EditTree, CAS RefTransaction,
// Signatures/BranchSignatures, Commit signing, MergeWouldKeepTree.
// ===========================================================================

#[test]
fn test_validate_index_format_bytes_and_edit_tree() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
    commit_files(
        &repo_dir,
        &[("a/b.txt", "1\n"), ("keep.txt", "2\n")],
        "init",
    );

    // Valid real Git v2 index passes; v4 index passes!
    let v2_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v2_bytes).unwrap();
    run_git(&repo_dir, &["update-index", "--index-version", "4"]);
    let v4_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v4_bytes).unwrap();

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
        validate_index_format_bytes(&make_empty_index_with_ext(b"link"))
            .unwrap_err()
            .contains("split")
    );
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"sdir"))
            .unwrap_err()
            .contains("sparse")
    );
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"XXXX"))
            .unwrap_err()
            .contains("unsupported Git index extension")
    );
    assert!(validate_index_format_bytes(&make_empty_index_with_ext(b"TREE")).is_ok());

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

#[test]
fn test_ref_transaction_cas_lock_guards_and_delete() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "c1");
    let c2 = commit_files(&repo_dir, &[("a.txt", "2\n")], "c2");
    let opened = open_default(&repo_dir);
    let actor = ActorSignature {
        name: "Publisher".into(),
        email: "pub@example.invalid".into(),
        unix_seconds: 1700000100,
        offset_minutes: 0,
    };

    // 1. Create new branch with guard on `refs/heads/main`!
    let mut exp = BTreeMap::new();
    exp.insert("refs/heads/main".to_string(), Some(c2));
    exp.insert("refs/heads/topic".to_string(), None);
    let tx = RefTransaction::prepare(
        &opened,
        Some("refs/heads/topic"),
        Some(c1),
        &exp,
        Some(actor.clone()),
        "create topic",
    )
    .unwrap();
    // While tx is held, a concurrent lock on `refs/heads/main` MUST fail!
    let mut main_only = BTreeMap::new();
    main_only.insert("refs/heads/main".to_string(), Some(c2));
    assert!(RefTransaction::lock_refs(&opened, &main_only).is_err());

    tx.commit().unwrap();
    assert_eq!(
        reference_exact(&opened, "refs/heads/topic").unwrap().id,
        Some(c1)
    );

    // 2. CAS mismatch -> RefTxError::Changed!
    let mut wrong = BTreeMap::new();
    wrong.insert("refs/heads/topic".to_string(), Some(c2));
    let err = RefTransaction::prepare(
        &opened,
        Some("refs/heads/topic"),
        Some(c2),
        &wrong,
        Some(actor.clone()),
        "stale",
    )
    .err()
    .unwrap();
    assert!(matches!(err, RefTxError::Changed { .. }), "got: {err}");

    // 3. Delete ref atomically!
    let mut del_exp = BTreeMap::new();
    del_exp.insert("refs/heads/topic".to_string(), Some(c1));
    let tx_del = RefTransaction::prepare(
        &opened,
        Some("refs/heads/topic"),
        None,
        &del_exp,
        Some(actor),
        "delete topic",
    )
    .unwrap();
    tx_del.commit().unwrap();
    assert!(reference_exact(&opened, "refs/heads/topic").is_err());
}

#[test]
fn test_signatures_branch_context_and_commit_signing_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "init");

    let br_cfg = tmp.path().join("branch-id.cfg");
    fs::write(
        &br_cfg,
        "[user]\nname = Branch Bot\nemail = bot@example.invalid\n",
    )
    .unwrap();
    run_git(&repo_dir, &["config", "user.name", "Main User"]);
    run_git(&repo_dir, &["config", "user.email", "main@example.invalid"]);
    run_git(
        &repo_dir,
        &[
            "config",
            "includeIf.onbranch:tasks.path",
            br_cfg.to_str().unwrap(),
        ],
    );

    let opened = open_default(&repo_dir);
    let sig_env = SignatureEnv {
        fallback_unix_secs: 1700000500,
        ..Default::default()
    };
    let main_sigs = resolve_signatures_from_records(&opened.effective_records, &sig_env).unwrap();
    assert_eq!(main_sigs.author.name, "Main User");
    let tasks_sigs =
        branch_signatures(&opened, &clean_env(), "refs/heads/tasks", &sig_env).unwrap();
    assert_eq!(tasks_sigs.author.name, "Branch Bot");
    assert_eq!(tasks_sigs.committer.email, "bot@example.invalid");

    // Signed commit buffer -> write_signed_commit -> extract_commit_signature -> git fsck!
    let tree_id = opened
        .repo
        .find_commit(c1)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let payload = commit_buffer(
        &opened,
        tree_id,
        &[c1],
        &tasks_sigs.author,
        &tasks_sigs.committer,
        "signed metadata commit\n",
    )
    .unwrap();
    let fake_sig =
        b"-----BEGIN PGP SIGNATURE-----\nVersion: Test\n\nabcd1234\n-----END PGP SIGNATURE-----\n";
    assert!(write_signed_commit(&opened, &payload, b"").is_err());
    let signed_id = write_signed_commit(&opened, &payload, fake_sig).unwrap();
    let (got_sig, got_payload) = extract_commit_signature(&opened, signed_id).unwrap();
    assert_eq!(got_sig, fake_sig);
    assert_eq!(got_payload, payload);
    // Unsigned commit returns error
    assert!(extract_commit_signature(&opened, c1).is_err());
    // Real `git fsck` accepts the signed commit object we wrote!
    run_git(
        &repo_dir,
        &[
            "update-ref",
            "refs/heads/signed-check",
            &signed_id.to_string(),
        ],
    );
    run_git(&repo_dir, &["fsck", "--strict"]);
}

#[test]
fn test_merge_would_keep_tree_and_cleanup_allowlist() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
    let _base = commit_files(&repo_dir, &[("a.txt", "one\n")], "base");
    run_git(&repo_dir, &["checkout", "-b", "topic"]);
    let topic_tip = commit_files(&repo_dir, &[("a.txt", "one\ntwo\n")], "topic");
    let topic_diverge = commit_files(&repo_dir, &[("b.txt", "extra\n")], "extra");

    // Squash-apply topic_tip's content onto main without making topic_tip an ancestor!
    run_git(&repo_dir, &["checkout", "main"]);
    let main_tip = commit_files(&repo_dir, &[("a.txt", "one\ntwo\n")], "squashed");

    let opened = open_default(&repo_dir);
    // topic_tip's changes are already in main_tip -> merge keeps destination tree!
    assert!(
        merge_would_keep_tree(
            &opened,
            &clean_env(),
            topic_tip,
            main_tip,
            "refs/heads/main",
            true
        )
        .unwrap()
    );
    // Unchecked-out branch simulation also returns true!
    assert!(
        merge_would_keep_tree(
            &opened,
            &clean_env(),
            topic_tip,
            main_tip,
            "refs/heads/main",
            false
        )
        .unwrap()
    );
    // topic_diverge adds b.txt -> merge does NOT keep destination tree!
    assert!(
        !merge_would_keep_tree(
            &opened,
            &clean_env(),
            topic_diverge,
            main_tip,
            "refs/heads/main",
            false
        )
        .unwrap()
    );

    // Benign merge display config is allowed; content merge policy is refused!
    run_git(&repo_dir, &["config", "merge.conflictstyle", "zdiff3"]);
    let opened2 = open_default(&repo_dir);
    assert!(
        merge_would_keep_tree(
            &opened2,
            &clean_env(),
            topic_tip,
            main_tip,
            "refs/heads/main",
            true
        )
        .unwrap()
    );
    run_git(&repo_dir, &["config", "merge.renormalize", "true"]);
    let opened3 = open_default(&repo_dir);
    let err = merge_would_keep_tree(
        &opened3,
        &clean_env(),
        topic_tip,
        main_tip,
        "refs/heads/main",
        true,
    )
    .unwrap_err();
    assert!(
        err.contains("unsupported cleanup merge policy"),
        "got: {err}"
    );
}
