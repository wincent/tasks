#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;

use gix::prelude::Write as ObjWrite;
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
use tasks::sparse_merge::{merge_clean_into_index, sparse_checkout_trees};
use tasks::store::TaskStore;
use tasks::transactions::{
    RefTransaction, RefTxError, SignatureEnv, TreeEdit, branch_signatures, commit_buffer,
    edit_tree, extract_commit_signature, local_offset_minutes, merge_would_keep_tree,
    resolve_signatures_from_records, validate_index_format_bytes, validate_index_format_file,
    write_signed_commit,
};
use tasks::worktrees::{ActorSignature, add_attached_worktree};
use tempfile::TempDir;

fn clean_env() -> DiscoveryEnv {
    DiscoveryEnv {
        git_config_nosystem: true,
        ..Default::default()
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

// ===========================================================================
// TASKS-307 REGRESSION TESTS: RefTransaction prepared lock continuity & APFS
// exact-case, raw gpgsig byte fidelity, wired index validation, local TZ.
// ===========================================================================

#[test]
fn test_ref_transaction_prepared_lock_continuity_exact_case_and_no_prevalidation_dirs() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "c1");
    let c2 = commit_files(&repo_dir, &[("a.txt", "2\n")], "c2");
    run_git(&repo_dir, &["branch", "topic", &c1.to_string()]);
    run_git(&repo_dir, &["branch", "lower/a", &c1.to_string()]);

    let opened = open_default(&repo_dir);
    let actor = ActorSignature {
        name: "Publisher".into(),
        email: "pub@example.invalid".into(),
        unix_seconds: 1700000100,
        offset_minutes: 0,
    };

    // 1. Prepared lock continuity: gix-ref's transaction holds `topic.lock` with
    //    the new OID already written from `prepare()` through `commit()` (same inode!).
    let mut exp = BTreeMap::new();
    exp.insert("refs/heads/main".to_string(), Some(c2));
    exp.insert("refs/heads/topic".to_string(), Some(c1));
    let tx = RefTransaction::prepare(
        &opened,
        Some("refs/heads/topic"),
        Some(c2),
        &exp,
        Some(actor.clone()),
        "advance topic",
    )
    .unwrap();

    let topic_lock = opened.common_dir.join("refs/heads/topic.lock");
    let topic_ref = opened.common_dir.join("refs/heads/topic");
    assert_eq!(
        fs::read_to_string(&topic_lock).unwrap(),
        format!("{c2}\n"),
        "target lock must already be prepared by gix-ref before commit()"
    );
    let lock_ino = fs::symlink_metadata(&topic_lock).unwrap().ino();

    // Concurrent prepare on target_ref and lock_refs on guard ref must both fail immediately.
    let mut topic_only = BTreeMap::new();
    topic_only.insert("refs/heads/topic".to_string(), Some(c1));
    assert!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/topic"),
            Some(c2),
            &topic_only,
            Some(actor.clone()),
            "race"
        )
        .is_err()
    );
    let mut main_only = BTreeMap::new();
    main_only.insert("refs/heads/main".to_string(), Some(c2));
    assert!(RefTransaction::lock_refs(&opened, &main_only).is_err());

    tx.commit().unwrap();
    assert!(!topic_lock.exists());
    assert_eq!(
        fs::symlink_metadata(&topic_ref).unwrap().ino(),
        lock_ino,
        "commit() must atomically rename the same lockfile prepared in prepare() with no unlock-relock gap"
    );
    assert_eq!(
        reference_exact(&opened, "refs/heads/topic").unwrap().id,
        Some(c2)
    );

    // 2. Dropping a prepared transaction rolls back cleanly without modifying the ref.
    let mut back_exp = BTreeMap::new();
    back_exp.insert("refs/heads/topic".to_string(), Some(c2));
    {
        let tx_abort = RefTransaction::prepare(
            &opened,
            Some("refs/heads/topic"),
            Some(c1),
            &back_exp,
            Some(actor.clone()),
            "will abort",
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&topic_lock).unwrap(), format!("{c1}\n"));
        drop(tx_abort);
    }
    assert!(!topic_lock.exists());
    assert_eq!(
        reference_exact(&opened, "refs/heads/topic").unwrap().id,
        Some(c2)
    );

    // 3. No `fs::create_dir_all` before validation succeeds, and CAS failure cleans up empty dirs.
    let mut bad_del = BTreeMap::new();
    bad_del.insert("refs/heads/no-dir-1/sub".to_string(), None);
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/no-dir-1/sub"),
            None,
            &bad_del,
            Some(actor.clone()),
            "invalid delete"
        ),
        Err(RefTxError::Other(_))
    ));
    assert!(!opened.common_dir.join("refs/heads/no-dir-1").exists());

    let bogus_oid = gix::ObjectId::from_hex(b"deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").unwrap();
    let mut bad_oid = BTreeMap::new();
    bad_oid.insert("refs/heads/no-dir-2/sub".to_string(), None);
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/no-dir-2/sub"),
            Some(bogus_oid),
            &bad_oid,
            Some(actor.clone()),
            "missing commit"
        ),
        Err(RefTxError::Other(_))
    ));
    assert!(!opened.common_dir.join("refs/heads/no-dir-2").exists());

    let bad_actor = ActorSignature {
        name: "Bad <Name>".into(),
        email: "bad@example.invalid".into(),
        unix_seconds: 1700000100,
        offset_minutes: 0,
    };
    let mut bad_committer = BTreeMap::new();
    bad_committer.insert("refs/heads/no-dir-3/sub".to_string(), None);
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/no-dir-3/sub"),
            Some(c1),
            &bad_committer,
            Some(bad_actor),
            "bad actor"
        ),
        Err(RefTxError::Other(_))
    ));
    assert!(!opened.common_dir.join("refs/heads/no-dir-3").exists());

    let mut absent_cas = BTreeMap::new();
    absent_cas.insert("refs/heads/no-dir-4/sub".to_string(), Some(c1));
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/no-dir-4/sub"),
            Some(c2),
            &absent_cas,
            Some(actor.clone()),
            "absent cas"
        ),
        Err(RefTxError::Changed { .. })
    ));
    assert!(!opened.common_dir.join("refs/heads/no-dir-4").exists());

    // 4. Pre-commit CAS failures map to `RefTxError::Changed` (never `Publication`).
    //    Includes `expected = None` when ref exists with different OID AND with same OID,
    //    stale delete, absent delete, and symbolic HEAD!
    let mut exists_diff = BTreeMap::new();
    exists_diff.insert("refs/heads/topic".to_string(), None);
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/topic"),
            Some(c1),
            &exists_diff,
            Some(actor.clone()),
            "already exists diff"
        ),
        Err(RefTxError::Changed { .. })
    ));
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/topic"),
            Some(c2),
            &exists_diff,
            Some(actor.clone()),
            "already exists same oid"
        ),
        Err(RefTxError::Changed { .. })
    ));
    let mut stale_del = BTreeMap::new();
    stale_del.insert("refs/heads/topic".to_string(), Some(c1));
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/topic"),
            None,
            &stale_del,
            Some(actor.clone()),
            "stale delete"
        ),
        Err(RefTxError::Changed { .. })
    ));
    let mut absent_del = BTreeMap::new();
    absent_del.insert("refs/heads/does-not-exist".to_string(), Some(c1));
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/does-not-exist"),
            None,
            &absent_del,
            Some(actor.clone()),
            "absent delete"
        ),
        Err(RefTxError::Changed { .. })
    ));
    let mut sym_head = BTreeMap::new();
    sym_head.insert("HEAD".to_string(), Some(c2));
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("HEAD"),
            Some(c1),
            &sym_head,
            Some(actor.clone()),
            "symbolic head"
        ),
        Err(RefTxError::Changed { .. })
    ));

    // 5. Exact-case verification on case-insensitive filesystems (APFS) and packed-refs.
    let mut wrong_case = BTreeMap::new();
    wrong_case.insert("refs/heads/Main".to_string(), Some(c2));
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/Main"),
            Some(c1),
            &wrong_case,
            Some(actor.clone()),
            "wrong case update"
        ),
        Err(RefTxError::Changed { .. })
    ));
    assert!(matches!(
        RefTransaction::prepare(
            &opened,
            Some("refs/heads/Main"),
            None,
            &wrong_case,
            Some(actor.clone()),
            "wrong case delete"
        ),
        Err(RefTxError::Changed { .. })
    ));
    assert!(matches!(
        RefTransaction::lock_refs(&opened, &wrong_case),
        Err(RefTxError::Changed { .. })
    ));
    assert_eq!(
        reference_exact(&opened, "refs/heads/main").unwrap().id,
        Some(c2),
        "refs/heads/main must remain untouched after wrong-case attempts"
    );

    // If filesystem is case-insensitive (e.g. macOS APFS), creating `refs/heads/Lower/b`
    // under existing directory `refs/heads/lower` must also fail closed.
    let fs_case_insensitive = opened.common_dir.join("refs/heads/Main").exists();
    if fs_case_insensitive {
        let mut wrong_dir_case = BTreeMap::new();
        wrong_dir_case.insert("refs/heads/Lower/b".to_string(), None);
        assert!(matches!(
            RefTransaction::prepare(
                &opened,
                Some("refs/heads/Lower/b"),
                Some(c2),
                &wrong_dir_case,
                Some(actor.clone()),
                "wrong parent dir case"
            ),
            Err(RefTxError::Changed { .. })
        ));
        assert!(!opened.common_dir.join("refs/heads/lower/b").exists());
    }

    // Packed-refs exact-case check.
    run_git(&repo_dir, &["pack-refs", "--all"]);
    let opened_packed = open_default(&repo_dir);
    assert!(matches!(
        RefTransaction::prepare(
            &opened_packed,
            Some("refs/heads/Main"),
            Some(c1),
            &wrong_case,
            Some(actor),
            "wrong case packed"
        ),
        Err(RefTxError::Changed { .. })
    ));
}

#[test]
fn test_raw_gpgsig_byte_fidelity_negative_zero_header_order_and_extra_headers() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "base");
    let opened = open_default(&repo_dir);
    let tree_id = opened
        .repo
        .find_commit(c1)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Raw unsigned commit payload with `-0000` timestamps, extra headers BEFORE
    // and AFTER `encoding`, multi-line extra header, and a fake `gpgsig` in body.
    let raw_payload = format!(
        concat!(
            "tree {tree_id}\n",
            "parent {c1}\n",
            "author Raw Author <raw@example.invalid> 1700000000 -0000\n",
            "committer Raw Committer <raw@example.invalid> 1700000000 -0000\n",
            "x-before first line\n",
            " second line\n",
            "encoding ISO-8859-1\n",
            "x-after trailing extra\n",
            "\n",
            "Subject line\n",
            "\n",
            "gpgsig FAKE-IN-BODY\n",
            "Body trailing text\n",
        ),
        tree_id = tree_id,
        c1 = c1,
    )
    .into_bytes();

    let sig =
        b"-----BEGIN PGP SIGNATURE-----\nVersion: Test\n\n  indented\nabcd1234\n-----END PGP SIGNATURE-----\n";
    let signed_id = write_signed_commit(&opened, &raw_payload, sig).unwrap();

    // Verify raw commit bytes in ODB preserve `-0000`, header ordering, and extra headers verbatim.
    let raw_obj = opened.repo.find_object(signed_id).unwrap();
    let raw_text = String::from_utf8(raw_obj.data.clone()).unwrap();
    assert!(
        raw_text.contains("1700000000 -0000\n"),
        "must preserve -0000 verbatim, got:\n{raw_text}"
    );
    let idx_before = raw_text
        .find("x-before first line\n second line\n")
        .unwrap();
    let idx_encoding = raw_text.find("encoding ISO-8859-1\n").unwrap();
    let idx_after = raw_text.find("x-after trailing extra\n").unwrap();
    let idx_gpgsig = raw_text
        .find("gpgsig -----BEGIN PGP SIGNATURE-----\n")
        .unwrap();
    let idx_sep = raw_text.find("\n\nSubject line\n").unwrap();
    assert!(idx_before < idx_encoding && idx_encoding < idx_after && idx_after < idx_gpgsig);
    assert!(idx_gpgsig < idx_sep);

    // Round-trip extract_commit_signature restores both signature and payload byte-for-byte.
    let (got_sig, got_payload) = extract_commit_signature(&opened, signed_id).unwrap();
    assert_eq!(got_sig, sig);
    assert_eq!(got_payload, raw_payload);

    // Real `git fsck --strict` accepts our spliced signed commit.
    run_git(
        &repo_dir,
        &[
            "update-ref",
            "refs/heads/raw-signed",
            &signed_id.to_string(),
        ],
    );
    run_git(&repo_dir, &["fsck", "--strict"]);

    // Reject signing a payload that already has a `gpgsig` header.
    assert!(write_signed_commit(&opened, &raw_obj.data, sig).is_err());

    // Non-terminal `gpgsig` header (placed between `committer` and `x-after`) strips cleanly
    // while preserving `-0000` and surrounding header order verbatim.
    let non_terminal_signed = format!(
        concat!(
            "tree {tree_id}\n",
            "author Raw Author <raw@example.invalid> 1700000000 -0000\n",
            "committer Raw Committer <raw@example.invalid> 1700000000 -0000\n",
            "gpgsig -----BEGIN SSH SIGNATURE-----\n",
            " line1\n",
            " -----END SSH SIGNATURE-----\n",
            "x-after preserved\n",
            "\n",
            "Body without trailing newline",
        ),
        tree_id = tree_id,
    )
    .into_bytes();
    let expected_stripped = format!(
        concat!(
            "tree {tree_id}\n",
            "author Raw Author <raw@example.invalid> 1700000000 -0000\n",
            "committer Raw Committer <raw@example.invalid> 1700000000 -0000\n",
            "x-after preserved\n",
            "\n",
            "Body without trailing newline",
        ),
        tree_id = tree_id,
    )
    .into_bytes();
    let nt_id =
        ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Commit, &non_terminal_signed).unwrap();
    let (nt_sig, nt_payload) = extract_commit_signature(&opened, nt_id).unwrap();
    assert_eq!(
        nt_sig,
        b"-----BEGIN SSH SIGNATURE-----\nline1\n-----END SSH SIGNATURE-----\n"
    );
    assert_eq!(nt_payload, expected_stripped);

    // Reject commits with multiple `gpgsig` headers.
    let dup_signed = format!(
        "tree {tree_id}\n\
author Raw Author <raw@example.invalid> 1700000000 -0000\n\
committer Raw Committer <raw@example.invalid> 1700000000 -0000\n\
gpgsig sig-one\n\
gpgsig sig-two\n\
\n\
dup\n"
    )
    .into_bytes();
    let dup_id = ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Commit, &dup_signed).unwrap();
    let dup_err = extract_commit_signature(&opened, dup_id).unwrap_err();
    assert!(dup_err.contains("multiple gpgsig"), "got: {dup_err}");

    // Unsigned commit whose body contains `gpgsig` must still be treated as unsigned!
    let unsigned_id =
        ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Commit, &raw_payload).unwrap();
    assert!(extract_commit_signature(&opened, unsigned_id).is_err());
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
fn test_validate_index_format_wired_into_inspect_sparse_merge_and_store() {
    for (ext, expected_substr) in [
        (b"link", "split Git index"),
        (b"sdir", "sparse Git index"),
        (b"XXXX", "unsupported Git index extension"),
    ] {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_repo(&repo_dir);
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
        let env = clean_env();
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
    init_repo(&repo_dir);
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
fn test_fallback_signature_uses_local_timezone_offset() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
    run_git(&repo_dir, &["config", "user.name", "Local User"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "local@example.invalid"],
    );
    commit_files(&repo_dir, &[("a.txt", "1\n")], "init");

    // 1. Direct unit check: fallback uses `local_offset_minutes(fallback_unix_secs)`,
    //    while explicit GIT_AUTHOR_DATE / GIT_COMMITTER_DATE still override it.
    let opened = open_default(&repo_dir);
    let fallback_ts = 1700000500i64;
    let sigs = resolve_signatures_from_records(
        &opened.effective_records,
        &SignatureEnv {
            fallback_unix_secs: fallback_ts,
            ..Default::default()
        },
    )
    .unwrap();
    let expected_off = local_offset_minutes(fallback_ts);
    assert_eq!(sigs.author.offset_minutes, expected_off);
    assert_eq!(sigs.committer.offset_minutes, expected_off);

    let explicit = resolve_signatures_from_records(
        &opened.effective_records,
        &SignatureEnv {
            author_date: Some("1700000500 -0700".to_string()),
            fallback_unix_secs: fallback_ts,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(explicit.author.offset_minutes, -420);
    assert_eq!(explicit.committer.offset_minutes, expected_off);

    // 2. Subprocess CLI check with non-UTC `TZ` (positive half-hour +0530 and negative -0500)
    //    proving real CLI commits use `localtime_r` (`tm_gmtoff`) instead of `+0000`!
    let empty_global_cfg = tmp.path().join("empty-gitconfig");
    fs::write(&empty_global_cfg, "").unwrap();
    let bin = env!("CARGO_BIN_EXE_tasks");
    let run_tasks = |tz: &str, author_date: Option<&str>, args: &[&str]| {
        let mut cmd = Command::new(bin);
        cmd.current_dir(&repo_dir)
            .env("TZ", tz)
            .env("HOME", tmp.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty_global_cfg)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_AUTHOR_DATE")
            .env_remove("GIT_COMMITTER_DATE")
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .args(args);
        if let Some(d) = author_date {
            cmd.env("GIT_AUTHOR_DATE", d);
        }
        let out = cmd.output().expect("spawn tasks");
        assert!(
            out.status.success(),
            "tasks {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // Bootstrap orphan refs/heads/tasks with `.tasks.yml` (local-only contract).
    let cfg_blob = {
        let mut child = Command::new("git")
            .current_dir(&repo_dir)
            .args(["hash-object", "-w", "--stdin"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty_global_cfg)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"prefix: TZTEST\n")
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let cfg_tree = {
        let mut child = Command::new("git")
            .current_dir(&repo_dir)
            .args(["mktree"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &empty_global_cfg)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        writeln!(
            child.stdin.as_mut().unwrap(),
            "100644 blob {cfg_blob}\t.tasks.yml"
        )
        .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let orphan_commit = run_git(
        &repo_dir,
        &["commit-tree", &cfg_tree, "-m", "chore: initialize tasks"],
    );
    run_git(
        &repo_dir,
        &["update-ref", "refs/heads/tasks", orphan_commit.trim(), ""],
    );

    run_tasks(
        "Asia/Kolkata",
        None,
        &["create", "Positive TZ", "--body", "body"],
    );
    let init_commit = run_git(&repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    let init_author = init_commit
        .lines()
        .find(|l| l.starts_with("author "))
        .unwrap();
    let init_committer = init_commit
        .lines()
        .find(|l| l.starts_with("committer "))
        .unwrap();
    assert!(
        init_author.ends_with(" +0530"),
        "expected +0530 author offset, got: {init_author}"
    );
    assert!(
        init_committer.ends_with(" +0530"),
        "expected +0530 committer offset, got: {init_committer}"
    );

    run_tasks("EST5", None, &["create", "Negative TZ", "--body", "body"]);
    let neg_commit = run_git(&repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    let neg_author = neg_commit
        .lines()
        .find(|l| l.starts_with("author "))
        .unwrap();
    let neg_committer = neg_commit
        .lines()
        .find(|l| l.starts_with("committer "))
        .unwrap();
    assert!(
        neg_author.ends_with(" -0500"),
        "expected -0500 author offset, got: {neg_author}"
    );
    assert!(
        neg_committer.ends_with(" -0500"),
        "expected -0500 committer offset, got: {neg_committer}"
    );

    run_tasks(
        "Asia/Kolkata",
        Some("1700000000 +0200"),
        &["create", "Override author date", "--body", "body"],
    );
    let ov_commit = run_git(&repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    let ov_author = ov_commit
        .lines()
        .find(|l| l.starts_with("author "))
        .unwrap();
    let ov_committer = ov_commit
        .lines()
        .find(|l| l.starts_with("committer "))
        .unwrap();
    assert!(
        ov_author.ends_with(" +0200"),
        "expected +0200 explicit author offset, got: {ov_author}"
    );
    assert!(
        ov_committer.ends_with(" +0530"),
        "expected +0530 local committer offset, got: {ov_committer}"
    );
}

#[test]
fn test_raw_extract_commit_signature_roundtrip_with_negative_zero_encoding_and_mergetag() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_repo(&repo_dir);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "base");
    run_git(&repo_dir, &["checkout", "-b", "side"]);
    let c2 = commit_files(&repo_dir, &[("b.txt", "2\n")], "side");
    run_git(&repo_dir, &["checkout", "main"]);
    let opened = open_default(&repo_dir);
    let tree_id = opened
        .repo
        .find_commit(c2)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Realistic signed merge commit payload containing `-0000` timestamps,
    // `encoding`, and a multi-line `mergetag` header (with a nested PGP
    // signature block inside the tag object).
    let raw_payload = format!(
        concat!(
            "tree {tree_id}\n",
            "parent {c1}\n",
            "parent {c2}\n",
            "author Merge Author <author@example.invalid> 1700000100 -0000\n",
            "committer Merge Committer <committer@example.invalid> 1700000200 -0000\n",
            "encoding ISO-8859-1\n",
            "mergetag object {c2}\n",
            " type commit\n",
            " tag v1.2.3\n",
            " tagger Tagger <tagger@example.invalid> 1700000150 -0000\n",
            " \n",
            " Signed release tag\n",
            " -----BEGIN PGP SIGNATURE-----\n",
            " \n",
            " VEFHU0lH\n",
            " -----END PGP SIGNATURE-----\n",
            "\n",
            "Merge tag 'v1.2.3' into main\n",
        ),
        tree_id = tree_id,
        c1 = c1,
        c2 = c2,
    )
    .into_bytes();

    let commit_sig =
        b"-----BEGIN PGP SIGNATURE-----\n\nQ09NTUlUU0lH\n-----END PGP SIGNATURE-----\n";
    let signed_id = write_signed_commit(&opened, &raw_payload, commit_sig).unwrap();

    // Roundtrip extracts the commit's `gpgsig` (NOT the nested signature inside `mergetag`)
    // and reproduces the exact unsigned payload byte-for-byte.
    let (got_sig, got_payload) = extract_commit_signature(&opened, signed_id).unwrap();
    assert_eq!(got_sig, commit_sig);
    assert_eq!(got_payload, raw_payload);

    // Real `git fsck --strict` accepts our commit with `encoding`, `mergetag`, `-0000`, and `gpgsig`.
    run_git(
        &repo_dir,
        &[
            "update-ref",
            "refs/heads/mergetag-signed",
            &signed_id.to_string(),
        ],
    );
    run_git(&repo_dir, &["fsck", "--strict"]);

    // Also test a commit where `gpgsig` precedes `mergetag`: stripping `gpgsig`
    // leaves `encoding`, `mergetag`, and `-0000` untouched.
    let gpgsig_before_mergetag = format!(
        concat!(
            "tree {tree_id}\n",
            "parent {c1}\n",
            "parent {c2}\n",
            "author Merge Author <author@example.invalid> 1700000100 -0000\n",
            "committer Merge Committer <committer@example.invalid> 1700000200 -0000\n",
            "encoding ISO-8859-1\n",
            "gpgsig -----BEGIN SSH SIGNATURE-----\n",
            " U1NIU0lH\n",
            " -----END SSH SIGNATURE-----\n",
            "mergetag object {c2}\n",
            " type commit\n",
            " tag v1.2.3\n",
            " tagger Tagger <tagger@example.invalid> 1700000150 -0000\n",
            " \n",
            " Signed release tag\n",
            " -----BEGIN PGP SIGNATURE-----\n",
            " \n",
            " VEFHU0lH\n",
            " -----END PGP SIGNATURE-----\n",
            "\n",
            "Merge tag 'v1.2.3' into main\n",
        ),
        tree_id = tree_id,
        c1 = c1,
        c2 = c2,
    )
    .into_bytes();
    let ordered_id = ObjWrite::write_buf(
        &opened.repo,
        gix::objs::Kind::Commit,
        &gpgsig_before_mergetag,
    )
    .unwrap();
    let (got_ssh_sig, got_stripped) = extract_commit_signature(&opened, ordered_id).unwrap();
    assert_eq!(
        got_ssh_sig,
        b"-----BEGIN SSH SIGNATURE-----\nU1NIU0lH\n-----END SSH SIGNATURE-----\n"
    );
    assert_eq!(got_stripped, raw_payload);
}

#[test]
fn test_validate_index_format_file_live_split_and_sparse_indexes() {
    // 1. Live split index created by `git update-index --split-index`.
    let tmp_split = TempDir::new().unwrap();
    let split_repo = tmp_split.path().join("split-repo");
    init_repo(&split_repo);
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
    init_repo(&sparse_repo);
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

    let sparse_init = Command::new("git")
        .current_dir(&sparse_repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["sparse-checkout", "init", "--cone", "--sparse-index"])
        .output()
        .expect("git sparse-checkout init");
    assert!(
        sparse_init.status.success(),
        "git sparse-checkout init --cone --sparse-index failed: {}",
        String::from_utf8_lossy(&sparse_init.stderr)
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
