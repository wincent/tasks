use std::fs;

use crate::fixtures::{commit_files, init_git_repo, open_default, run_git};
use tasks::history::{
    HistoryRecordRequest, TOPIC_BLOB_CONFLICT_MARKER, TOPIC_BLOB_INVALID_UTF8,
    TOPIC_BLOB_TOPIC_HEADER, commit_info, history_paths_unsorted, history_record, history_records,
    scan_topic_blobs, tree_changes, tree_ticket_entries,
};
use tasks::inspect::tree_at;
use tasks::transactions::{TreeEdit, edit_tree, validate_index_format_bytes};
use tempfile::TempDir;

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
