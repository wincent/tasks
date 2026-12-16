use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use gix::bstr::{BStr, BString};
use gix::index::entry::{Flags, Mode, Stat};
use gix::objs::tree::EntryKind;
use gix::prelude::Write as ObjWrite;

use super::merge::{TreeSideChanges, collect_three_way_paths};
use super::transition::{apply_sparse_plan, plan_sparse_transition, prune_empty_parents};
use super::tree::{
    TreeLookupCache, TreeLookupStats, check_staged_vs_baseline, diff_tree_entries, join_entry_path,
    validate_three_way_merge_inputs,
};
use super::*;

#[test]
fn prune_empty_parents_prunes_empty_dirs_and_never_traverses_symlinks() {
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path().join("wt");
    let outside = tmp.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir_all(outside.join("b")).unwrap();

    // 1. Prunes nested empty parent directories up to (but not including) root.
    fs::create_dir_all(root.join("a/b/c")).unwrap();
    prune_empty_parents(&root, b"a/b/c/file.txt");
    assert!(root.is_dir());
    assert!(!root.join("a").exists());

    // 2. Stops at non-empty ancestor directory.
    fs::create_dir_all(root.join("keep/sub/deep")).unwrap();
    fs::write(root.join("keep/stay.txt"), b"stay").unwrap();
    prune_empty_parents(&root, b"keep/sub/deep/removed.txt");
    assert!(!root.join("keep/sub").exists());
    assert!(root.join("keep/stay.txt").is_file());

    // 3. Swapped ancestor symlink: refuses to traverse `a` and leaves outside/b intact.
    symlink(&outside, root.join("a")).unwrap();
    prune_empty_parents(&root, b"a/b/removed.txt");
    assert!(outside.join("b").is_dir());
    assert!(
        fs::symlink_metadata(root.join("a"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // 4. Swapped leaf parent symlink: refuses AT_REMOVEDIR on symlink without
    //    unlinking the symlink or removing the target directory.
    fs::create_dir_all(root.join("real")).unwrap();
    symlink(outside.join("b"), root.join("real/sym")).unwrap();
    prune_empty_parents(&root, b"real/sym/removed.txt");
    assert!(outside.join("b").is_dir());
    assert!(
        fs::symlink_metadata(root.join("real/sym"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(root.join("real").is_dir());
}

#[test]
fn collect_three_way_paths_preserves_simultaneous_rename_and_addition() {
    use gix::object::tree::diff::ChangeDetached;
    use gix::objs::tree::EntryMode;

    let blob_mode = EntryMode::from(EntryKind::Blob);
    let id = |byte: u8| {
        let mut bytes = [0u8; 20];
        bytes[19] = byte;
        gix::ObjectId::Sha1(bytes)
    };

    let make_rename = || ChangeDetached::Rewrite {
        source_location: BString::from("a"),
        source_entry_mode: blob_mode,
        source_relation: None,
        source_id: id(1),
        entry_mode: blob_mode,
        id: id(2),
        location: BString::from("b"),
        relation: None,
        similarity: None,
        copy: false,
    };
    let make_add_a = || ChangeDetached::Addition {
        location: BString::from("a"),
        relation: None,
        entry_mode: blob_mode,
        id: id(3),
    };
    let make_mod_a = |oid: gix::ObjectId| ChangeDetached::Modification {
        location: BString::from("a"),
        previous_entry_mode: blob_mode,
        previous_id: id(1),
        entry_mode: blob_mode,
        id: oid,
    };

    // 1. Simultaneous rename `a -> b` + add `a` in EITHER emission order
    //    preserves both `a` and `b` when the other side modifies `a`.
    for reverse in [false, true] {
        let mut ours = TreeSideChanges::default();
        ours.record_change(make_mod_a(id(4)));

        let mut theirs = TreeSideChanges::default();
        if reverse {
            theirs.record_change(make_add_a());
            theirs.record_change(make_rename());
        } else {
            theirs.record_change(make_rename());
            theirs.record_change(make_add_a());
        }

        let paths = collect_three_way_paths(&ours, &theirs);
        assert_eq!(
            paths,
            BTreeSet::from([BString::from("a"), BString::from("b")]),
            "reverse={reverse}: both renamed dest `b` and added `a` must be checked"
        );
    }

    // 2. Copy rewrite `a -> b` (`copy: true`) alongside `Modification("a")`
    //    preserves both `a` (base modification) and `b` (addition) regardless
    //    of emission order.
    for reverse in [false, true] {
        let mut ours = TreeSideChanges::default();
        ours.record_change(make_mod_a(id(4)));
        ours.record_change(ChangeDetached::Addition {
            location: BString::from("b"),
            relation: None,
            entry_mode: blob_mode,
            id: id(5),
        });

        let mut theirs = TreeSideChanges::default();
        let copy_b = ChangeDetached::Rewrite {
            source_location: BString::from("a"),
            source_entry_mode: blob_mode,
            source_relation: None,
            source_id: id(1),
            entry_mode: blob_mode,
            id: id(6),
            location: BString::from("b"),
            relation: None,
            similarity: None,
            copy: true,
        };
        let mod_a = make_mod_a(id(7));
        if reverse {
            theirs.record_change(mod_a);
            theirs.record_change(copy_b);
        } else {
            theirs.record_change(copy_b);
            theirs.record_change(mod_a);
        }

        let paths = collect_three_way_paths(&ours, &theirs);
        assert_eq!(
            paths,
            BTreeSet::from([BString::from("a"), BString::from("b")]),
            "reverse={reverse}: copy rewrite must not collide with modification of source `a`"
        );
    }

    // 3. Rename/rename (1-to-2) checks both rename destinations.
    let mut ours = TreeSideChanges::default();
    ours.record_change(make_rename());
    let mut theirs = TreeSideChanges::default();
    theirs.record_change(ChangeDetached::Rewrite {
        source_location: BString::from("a"),
        source_entry_mode: blob_mode,
        source_relation: None,
        source_id: id(1),
        entry_mode: blob_mode,
        id: id(8),
        location: BString::from("c"),
        relation: None,
        similarity: None,
        copy: false,
    });
    assert_eq!(
        collect_three_way_paths(&ours, &theirs),
        BTreeSet::from([BString::from("b"), BString::from("c")])
    );
}

fn test_env(home: &Path) -> crate::discovery::DiscoveryEnv {
    crate::discovery::DiscoveryEnv {
        home: Some(home.to_path_buf()),
        xdg_config_home: Some(home.join(".config")),
        git_config_global: Some(std::path::PathBuf::from("/dev/null")),
        git_config_nosystem: true,
        ..crate::discovery::DiscoveryEnv::default()
    }
}

fn write_raw_tree(
    repo: &gix::Repository,
    mut entries: Vec<gix::objs::tree::Entry>,
) -> gix::ObjectId {
    use gix::objs::WriteTo;
    entries.sort_by(|a, b| {
        gix::objs::tree::name_order(
            a.filename.as_bstr(),
            a.mode.is_tree(),
            b.filename.as_bstr(),
            b.mode.is_tree(),
        )
    });
    let tree = gix::objs::Tree { entries };
    let mut raw = Vec::new();
    tree.write_to(&mut raw).unwrap();
    ObjWrite::write_buf(repo, gix::objs::Kind::Tree, &raw).unwrap()
}

#[test]
fn sparse_checkout_trees_skips_untouched_subtrees_without_sparse_policy() {
    use crate::discovery::{OpenHooks, open_fail_closed};
    use gix::objs::tree::Entry as TreeEntryObj;

    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let repo = gix::init(&repo_dir).unwrap();

    let blob_v1 = repo.write_blob(b"v1\n").unwrap().detach();
    let blob_v2 = repo.write_blob(b"v2\n").unwrap().detach();
    let blob_untouched = repo.write_blob(b"untouched\n").unwrap().detach();
    // Deliberately non-existent subtree OID shared identically by base and target trees.
    // Calling `index_from_tree` would fail trying to read this missing tree object.
    let missing_subtree_oid = gix::ObjectId::Sha1([0xab; 20]);

    let base_tree = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "changed.txt".into(),
                oid: blob_v1,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "untouched".into(),
                oid: missing_subtree_oid,
            },
        ],
    );
    let target_tree = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "changed.txt".into(),
                oid: blob_v2,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "untouched".into(),
                oid: missing_subtree_oid,
            },
        ],
    );

    fs::write(repo_dir.join("changed.txt"), b"v1\n").unwrap();
    let mut idx_state = gix::index::State::new(repo.object_hash());
    idx_state.dangerously_push_entry(
        Stat::default(),
        blob_v1,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"changed.txt"),
    );
    let untouched_stat = Stat {
        size: 10,
        ..Stat::default()
    };
    idx_state.dangerously_push_entry(
        untouched_stat,
        blob_untouched,
        Flags::ASSUME_VALID,
        Mode::FILE,
        BStr::new(b"untouched/deep.txt"),
    );
    idx_state.sort_entries();
    let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
    idx_file
        .write(Default::default(), Default::default())
        .unwrap();

    let env = test_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    sparse_checkout_trees(&opened, base_tree, target_tree).unwrap();

    assert_eq!(
        fs::read_to_string(repo_dir.join("changed.txt")).unwrap(),
        "v2\n"
    );
    let updated_idx = opened.repo.open_index().unwrap();
    assert_eq!(updated_idx.entries().len(), 2);
    let changed = updated_idx
        .entry_by_path(BStr::new(b"changed.txt"))
        .unwrap();
    assert_eq!(changed.id, blob_v2);
    let untouched = updated_idx
        .entry_by_path(BStr::new(b"untouched/deep.txt"))
        .unwrap();
    assert_eq!(untouched.id, blob_untouched);
    assert_eq!(untouched.stat.size, 10);
    assert!(untouched.flags.contains(Flags::ASSUME_VALID));
}

#[test]
fn sparse_checkout_trees_skips_untouched_subtrees_with_sparse_policy_enabled() {
    use crate::discovery::{OpenHooks, open_fail_closed};
    use gix::objs::tree::Entry as TreeEntryObj;

    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let repo = gix::init(&repo_dir).unwrap();

    let blob_v1 = repo.write_blob(b"v1\n").unwrap().detach();
    let blob_v2 = repo.write_blob(b"v2\n").unwrap().detach();
    let blob_untouched = repo.write_blob(b"omitted\n").unwrap().detach();
    let missing_subtree_oid = gix::ObjectId::Sha1([0xcd; 20]);

    let selected_v1 = write_raw_tree(
        &repo,
        vec![TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: "a.txt".into(),
            oid: blob_v1,
        }],
    );
    let selected_v2 = write_raw_tree(
        &repo,
        vec![TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: "a.txt".into(),
            oid: blob_v2,
        }],
    );
    let base_tree = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "selected".into(),
                oid: selected_v1,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "untouched".into(),
                oid: missing_subtree_oid,
            },
        ],
    );
    let target_tree = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "selected".into(),
                oid: selected_v2,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "untouched".into(),
                oid: missing_subtree_oid,
            },
        ],
    );

    let git_dir = repo.git_dir();
    let mut config = fs::read_to_string(git_dir.join("config")).unwrap();
    config.push_str("\n[core]\n\tsparseCheckout = true\n\tsparseCheckoutCone = true\n");
    fs::write(git_dir.join("config"), config).unwrap();
    fs::create_dir_all(git_dir.join("info")).unwrap();
    fs::write(
        git_dir.join("info/sparse-checkout"),
        b"/*\n!/*/\n/selected/\n",
    )
    .unwrap();

    fs::create_dir_all(repo_dir.join("selected")).unwrap();
    fs::write(repo_dir.join("selected/a.txt"), b"v1\n").unwrap();

    let mut idx_state = gix::index::State::new(repo.object_hash());
    idx_state.dangerously_push_entry(
        Stat::default(),
        blob_v1,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"selected/a.txt"),
    );
    idx_state.dangerously_push_entry(
        Stat::default(),
        blob_untouched,
        Flags::SKIP_WORKTREE | Flags::EXTENDED,
        Mode::FILE,
        BStr::new(b"untouched/deep.txt"),
    );
    idx_state.sort_entries();
    let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
    idx_file
        .write(Default::default(), Default::default())
        .unwrap();

    let env = test_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    sparse_checkout_trees(&opened, base_tree, target_tree).unwrap();

    assert_eq!(
        fs::read_to_string(repo_dir.join("selected/a.txt")).unwrap(),
        "v2\n"
    );
    assert!(!repo_dir.join("untouched").exists());
    let updated_idx = opened.repo.open_index().unwrap();
    let sel = updated_idx
        .entry_by_path(BStr::new(b"selected/a.txt"))
        .unwrap();
    assert_eq!(sel.id, blob_v2);
    assert!(!sel.flags.contains(Flags::SKIP_WORKTREE));
    let omitted = updated_idx
        .entry_by_path(BStr::new(b"untouched/deep.txt"))
        .unwrap();
    assert_eq!(omitted.id, blob_untouched);
    assert!(omitted.flags.contains(Flags::SKIP_WORKTREE));
}

#[test]
fn check_staged_vs_baseline_matches_tree_order_for_tricky_filenames() {
    use gix::objs::tree::Entry as TreeEntryObj;

    let tmp = tempfile::TempDir::new().unwrap();
    let repo = gix::init(tmp.path().join("repo")).unwrap();
    let blob1 = repo.write_blob(b"1\n").unwrap().detach();
    let blob2 = repo.write_blob(b"2\n").unwrap().detach();

    let ad_tree = write_raw_tree(
        &repo,
        vec![TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: "y".into(),
            oid: blob1,
        }],
    );
    let a_tree = write_raw_tree(
        &repo,
        vec![TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: "x".into(),
            oid: blob1,
        }],
    );
    // Exercises Git tree name_order boundary around '/' (ASCII 47):
    // '-' (45) < '.' (46) < '/' (47) < '0' (48) < '_' (95).
    let base_tree = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "a-b".into(),
                oid: blob1,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "a.c".into(),
                oid: blob1,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "a.d".into(),
                oid: ad_tree,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "a".into(),
                oid: a_tree,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "a0".into(),
                oid: blob1,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "a_".into(),
                oid: blob1,
            },
        ],
    );

    let build_index = |entries: &[(&[u8], gix::ObjectId)]| {
        let mut state = gix::index::State::new(repo.object_hash());
        for &(path, id) in entries {
            state.dangerously_push_entry(
                Stat::default(),
                id,
                Flags::empty(),
                Mode::FILE,
                BStr::new(path),
            );
        }
        state.sort_entries();
        state
    };

    let base_entries: &[(&[u8], gix::ObjectId)] = &[
        (b"a-b", blob1),
        (b"a.c", blob1),
        (b"a.d/y", blob1),
        (b"a/x", blob1),
        (b"a0", blob1),
        (b"a_", blob1),
    ];

    // 1. Exact match passes.
    let protect = test_protect_options();
    let clean_idx = build_index(base_entries);
    check_staged_vs_baseline(&repo, base_tree, &clean_idx, None, protect).unwrap();

    // 2. Staged modification fails with None diff, passes when matching tree_diff.after.
    let mod_idx = build_index(&[
        (b"a-b", blob1),
        (b"a.c", blob1),
        (b"a.d/y", blob1),
        (b"a/x", blob2),
        (b"a0", blob1),
        (b"a_", blob1),
    ]);
    assert_eq!(
        check_staged_vs_baseline(&repo, base_tree, &mod_idx, None, protect),
        Err(SparseMergeError::StagedConflict("a/x".to_string()))
    );
    let mut diff = BTreeMap::new();
    diff.insert(
        BString::from("a/x"),
        TreeDiffEntry {
            before: Some(TreeEntry {
                id: blob1,
                mode: Mode::FILE,
            }),
            after: Some(TreeEntry {
                id: blob2,
                mode: Mode::FILE,
            }),
        },
    );
    check_staged_vs_baseline(&repo, base_tree, &mod_idx, Some(&diff), protect).unwrap();

    // 3. Staged deletion fails unless tree_diff deletes that path.
    let del_idx = build_index(&[
        (b"a-b", blob1),
        (b"a.c", blob1),
        (b"a/x", blob1),
        (b"a0", blob1),
        (b"a_", blob1),
    ]);
    assert_eq!(
        check_staged_vs_baseline(&repo, base_tree, &del_idx, Some(&diff), protect),
        Err(SparseMergeError::StagedConflict("a.d/y".to_string()))
    );
    diff.insert(
        BString::from("a.d/y"),
        TreeDiffEntry {
            before: Some(TreeEntry {
                id: blob1,
                mode: Mode::FILE,
            }),
            after: None,
        },
    );
    check_staged_vs_baseline(&repo, base_tree, &del_idx, Some(&diff), protect).unwrap();

    // 4. Staged addition at tail fails unless tree_diff adds the exact same entry.
    let add_idx = build_index(&[
        (b"a-b", blob1),
        (b"a.c", blob1),
        (b"a.d/y", blob1),
        (b"a/x", blob1),
        (b"a0", blob1),
        (b"a_", blob1),
        (b"zzz", blob2),
    ]);
    assert_eq!(
        check_staged_vs_baseline(&repo, base_tree, &add_idx, Some(&diff), protect),
        Err(SparseMergeError::StagedConflict("zzz".to_string()))
    );
    diff.insert(
        BString::from("zzz"),
        TreeDiffEntry {
            before: None,
            after: Some(TreeEntry {
                id: blob2,
                mode: Mode::FILE,
            }),
        },
    );
    check_staged_vs_baseline(&repo, base_tree, &add_idx, Some(&diff), protect).unwrap();
}

#[test]
fn tree_lookup_cache_reads_only_ancestor_gitattributes_for_selected_paths() {
    use gix::objs::tree::Entry as TreeEntryObj;

    let tmp = tempfile::TempDir::new().unwrap();
    let repo = gix::init(tmp.path().join("repo")).unwrap();
    let root_attr = repo.write_blob(b"*.txt text\n").unwrap().detach();
    let sub_attr = repo.write_blob(b"*.txt eol=lf\n").unwrap().detach();
    let file_blob = repo.write_blob(b"hello\n").unwrap().detach();
    let missing_subtree_oid = gix::ObjectId::Sha1([0xef; 20]);

    let sub_tree = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: ".gitattributes".into(),
                oid: sub_attr,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "file.txt".into(),
                oid: file_blob,
            },
        ],
    );
    let root_tree = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: ".gitattributes".into(),
                oid: root_attr,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "sub".into(),
                oid: sub_tree,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "untouched".into(),
                oid: missing_subtree_oid,
            },
        ],
    );

    let mut cache = TreeLookupCache::new(
        &repo,
        root_tree,
        gix::validate::path::component::Options {
            protect_windows: false,
            protect_hfs: true,
            protect_ntfs: true,
        },
    );
    let attr_idx = cache
        .build_attr_index([BStr::new(b"sub/file.txt")], false)
        .unwrap();
    let found: Vec<(BString, gix::ObjectId)> = attr_idx
        .entries()
        .iter()
        .map(|e| (e.path(&attr_idx).to_owned(), e.id))
        .collect();
    assert_eq!(
        found,
        vec![
            (BString::from(".gitattributes"), root_attr),
            (BString::from("sub/.gitattributes"), sub_attr),
        ]
    );
}

fn write_raw_tree_bytes(
    repo: &gix::Repository,
    entries: &[(&[u8], &[u8], gix::ObjectId)],
) -> gix::ObjectId {
    let mut raw = Vec::new();
    for &(mode, name, oid) in entries {
        raw.extend_from_slice(mode);
        raw.push(b' ');
        raw.extend_from_slice(name);
        raw.push(0);
        raw.extend_from_slice(oid.as_bytes());
    }
    ObjWrite::write_buf(repo, gix::objs::Kind::Tree, &raw).unwrap()
}

fn test_protect_options() -> gix::validate::path::component::Options {
    gix::validate::path::component::Options {
        protect_windows: false,
        protect_hfs: true,
        protect_ntfs: true,
    }
}

#[test]
fn diff_tree_entries_rejects_malformed_raw_names_and_empty_protected_dirs() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut repo = gix::init(tmp.path().join("repo")).unwrap();
    repo.objects.enable_object_memory();

    let protect = test_protect_options();
    let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());
    let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"payload\n").unwrap();
    let base = write_raw_tree_bytes(&repo, &[(b"100644", b"ok.txt", blob)]);
    let nested_ok = write_raw_tree_bytes(&repo, &[(b"100644", b"c.txt", blob)]);

    // 1. Raw blob or tree name containing '/' (would look valid if flattened first).
    let slash_blob = write_raw_tree_bytes(&repo, &[(b"100644", b"foo/bar", blob)]);
    assert!(
        diff_tree_entries(&repo, base, slash_blob, protect).is_err(),
        "blob entry with '/' in raw filename must fail closed"
    );
    let slash_tree = write_raw_tree_bytes(&repo, &[(b"40000", b"foo/bar", nested_ok)]);
    assert!(
        diff_tree_entries(&repo, base, slash_tree, protect).is_err(),
        "tree entry with '/' in raw filename must fail closed"
    );

    // 2. Empty raw entry name on blob or tree (would be dropped by path flattening).
    let empty_name_blob = write_raw_tree_bytes(&repo, &[(b"100644", b"", blob)]);
    assert!(
        diff_tree_entries(&repo, base, empty_name_blob, protect).is_err(),
        "empty raw blob name must fail closed"
    );
    let empty_name_tree = write_raw_tree_bytes(&repo, &[(b"40000", b"", nested_ok)]);
    assert!(
        diff_tree_entries(&repo, base, empty_name_tree, protect).is_err(),
        "empty raw tree name must fail closed"
    );

    // 3. Relative names '.' and '..' on blobs and empty directories.
    for bad_name in [b"." as &[u8], b".."] {
        let rel_blob = write_raw_tree_bytes(&repo, &[(b"100644", bad_name, blob)]);
        assert!(diff_tree_entries(&repo, base, rel_blob, protect).is_err());
        let rel_dir = write_raw_tree_bytes(&repo, &[(b"40000", bad_name, empty_tree)]);
        assert!(diff_tree_entries(&repo, base, rel_dir, protect).is_err());
    }

    // 4. Tree-only changes: empty protected directories at root and nested,
    //    covering ASCII, NTFS shortname, HFS-ignorable codepoint, and deletions.
    for protected_dir in [
        b".git" as &[u8],
        b".GIT",
        b"GIT~1",
        ".g\u{200c}it".as_bytes(),
    ] {
        let root_empty = write_raw_tree_bytes(
            &repo,
            &[
                (b"40000", protected_dir, empty_tree),
                (b"100644", b"ok.txt", blob),
            ],
        );
        assert!(
            diff_tree_entries(&repo, base, root_empty, protect).is_err(),
            "adding empty protected dir {:?} must fail closed",
            BStr::new(protected_dir)
        );
        assert!(
            diff_tree_entries(&repo, root_empty, base, protect).is_err(),
            "deleting empty protected dir {:?} must fail closed",
            BStr::new(protected_dir)
        );

        let sub_with_empty = write_raw_tree_bytes(&repo, &[(b"40000", protected_dir, empty_tree)]);
        let nested_empty = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"ok.txt", blob),
                (b"40000", b"sub", sub_with_empty),
            ],
        );
        assert!(
            diff_tree_entries(&repo, base, nested_empty, protect).is_err(),
            "nested empty protected dir {:?} must fail closed",
            BStr::new(protected_dir)
        );
    }

    // 5. Symlinked `.gitmodules` fails on addition, deletion, and mode transitions.
    let sym_gm = write_raw_tree_bytes(&repo, &[(b"120000", b".gitmodules", blob)]);
    let reg_gm = write_raw_tree_bytes(&repo, &[(b"100644", b".gitmodules", blob)]);
    assert!(diff_tree_entries(&repo, base, sym_gm, protect).is_err());
    assert!(diff_tree_entries(&repo, sym_gm, base, protect).is_err());
    assert!(diff_tree_entries(&repo, reg_gm, sym_gm, protect).is_err());
    assert!(diff_tree_entries(&repo, sym_gm, reg_gm, protect).is_err());

    // 6. A valid empty directory passes raw validation cleanly.
    let valid_empty = write_raw_tree_bytes(
        &repo,
        &[
            (b"40000", b"empty", empty_tree),
            (b"100644", b"ok.txt", blob),
        ],
    );
    let diff = diff_tree_entries(&repo, base, valid_empty, protect).unwrap();
    assert!(diff.is_empty());
}

#[test]
fn diff_tree_entries_rejects_noncanonical_raw_modes_and_malformed_tree_structure() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut repo = gix::init(tmp.path().join("repo")).unwrap();
    repo.objects.enable_object_memory();

    let protect = test_protect_options();
    let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());
    let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"payload\n").unwrap();
    let canonical_file = write_raw_tree_bytes(&repo, &[(b"100644", b"f.txt", blob)]);
    let canonical_dir = write_raw_tree_bytes(&repo, &[(b"40000", b"d", empty_tree)]);

    // 1. Noncanonical blob, invalid file-type, symlink, and commit modes.
    for bad_mode in [
        b"100664" as &[u8],
        b"100600",
        b"100777",
        b"140000",
        b"010000",
        b"000000",
        b"120755",
        b"160755",
    ] {
        let malformed = write_raw_tree_bytes(&repo, &[(bad_mode, b"f.txt", blob)]);
        assert!(
            diff_tree_entries(&repo, empty_tree, malformed, protect).is_err(),
            "adding mode {:?} must fail closed",
            BStr::new(bad_mode)
        );
        assert!(
            diff_tree_entries(&repo, canonical_file, malformed, protect).is_err(),
            "changing mode 100644 -> {:?} on same OID must fail closed",
            BStr::new(bad_mode)
        );
    }

    // 2. Zero-padded and permission-bearing tree modes (even on identical subtree OID).
    for bad_tree_mode in [b"040000" as &[u8], b"040755"] {
        let malformed_dir = write_raw_tree_bytes(&repo, &[(bad_tree_mode, b"d", empty_tree)]);
        assert!(
            diff_tree_entries(&repo, empty_tree, malformed_dir, protect).is_err(),
            "adding tree mode {:?} must fail closed",
            BStr::new(bad_tree_mode)
        );
        assert!(
            diff_tree_entries(&repo, canonical_dir, malformed_dir, protect).is_err(),
            "changing tree mode 40000 -> {:?} on same OID must fail closed",
            BStr::new(bad_tree_mode)
        );
    }

    // 3. Unsorted tree entries fail closed.
    let unsorted = write_raw_tree_bytes(
        &repo,
        &[(b"100644", b"b.txt", blob), (b"100644", b"a.txt", blob)],
    );
    assert!(diff_tree_entries(&repo, empty_tree, unsorted, protect).is_err());

    // 4. Same-tree file/directory collision fails closed even with an
    //    intervening entry in canonical `name_order` (`"a" < "a-b" < "a/"`).
    let sub = write_raw_tree_bytes(&repo, &[(b"100644", b"x.txt", blob)]);
    let collision = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a", blob),
            (b"100644", b"a-b", blob),
            (b"40000", b"a", sub),
        ],
    );
    assert!(diff_tree_entries(&repo, empty_tree, collision, protect).is_err());
}

#[test]
fn tree_lookup_cache_and_staged_baseline_validate_raw_tree_entries() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut repo = gix::init(tmp.path().join("repo")).unwrap();
    repo.objects.enable_object_memory();

    let protect = test_protect_options();
    let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"hello\n").unwrap();
    let leaf_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"file.txt", blob)]);

    // 1. TreeLookupCache rejects noncanonical ancestor tree mode, protected
    //    ancestor directory, noncanonical leaf mode, and noncanonical .gitattributes.
    let bad_dir_mode = write_raw_tree_bytes(&repo, &[(b"040755", b"sub", leaf_tree)]);
    assert!(
        TreeLookupCache::new(&repo, bad_dir_mode, protect)
            .lookup_leaf(BStr::new(b"sub/file.txt"))
            .is_err()
    );
    let dotgit_dir = write_raw_tree_bytes(&repo, &[(b"40000", b".git", leaf_tree)]);
    assert!(
        TreeLookupCache::new(&repo, dotgit_dir, protect)
            .lookup_leaf(BStr::new(b".git/file.txt"))
            .is_err()
    );
    let bad_leaf_mode = write_raw_tree_bytes(&repo, &[(b"100664", b"file.txt", blob)]);
    assert!(
        TreeLookupCache::new(&repo, bad_leaf_mode, protect)
            .lookup_leaf(BStr::new(b"file.txt"))
            .is_err()
    );
    let bad_attr_mode = write_raw_tree_bytes(
        &repo,
        &[
            (b"100664", b".gitattributes", blob),
            (b"100644", b"file.txt", blob),
        ],
    );
    assert!(
        TreeLookupCache::new(&repo, bad_attr_mode, protect)
            .build_attr_index([BStr::new(b"file.txt")], false)
            .is_err()
    );
    let unsorted_target = write_raw_tree_bytes(
        &repo,
        &[(b"100644", b"z.txt", blob), (b"100644", b"a.txt", blob)],
    );
    assert!(
        TreeLookupCache::new(&repo, unsorted_target, protect)
            .lookup_leaf(BStr::new(b"a.txt"))
            .is_err()
    );
    let dup_target = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a", blob),
            (b"100644", b"a-b", blob),
            (b"40000", b"a", leaf_tree),
        ],
    );
    assert!(
        TreeLookupCache::new(&repo, dup_target, protect)
            .lookup_leaf(BStr::new(b"a"))
            .is_err()
    );

    // 2. check_staged_vs_baseline rejects malformed baseline trees.
    let empty_idx = gix::index::State::new(repo.object_hash());
    let slash_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"a/b", blob)]);
    assert!(matches!(
        check_staged_vs_baseline(&repo, slash_tree, &empty_idx, None, protect),
        Err(SparseMergeError::Other(_))
    ));
    let bad_mode_tree = write_raw_tree_bytes(&repo, &[(b"140000", b"sock", blob)]);
    assert!(matches!(
        check_staged_vs_baseline(&repo, bad_mode_tree, &empty_idx, None, protect),
        Err(SparseMergeError::Other(_))
    ));
    let dotgit_tree = write_raw_tree_bytes(&repo, &[(b"40000", b".git", leaf_tree)]);
    assert!(matches!(
        check_staged_vs_baseline(&repo, dotgit_tree, &empty_idx, None, protect),
        Err(SparseMergeError::Other(_))
    ));
    let unsorted_tree = write_raw_tree_bytes(
        &repo,
        &[(b"100644", b"z.txt", blob), (b"100644", b"a.txt", blob)],
    );
    assert!(matches!(
        check_staged_vs_baseline(&repo, unsorted_tree, &empty_idx, None, protect),
        Err(SparseMergeError::Other(_))
    ));
}

#[test]
fn sparse_merge_refuses_malformed_tree_before_publishing_objects_or_merge_head() {
    use crate::discovery::{OpenHooks, open_fail_closed};

    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let repo = gix::init(&repo_dir).unwrap();

    let blob_v1 = repo.write_blob(b"v1\n").unwrap().detach();
    let blob_evil = repo.write_blob(b"evil\n").unwrap().detach();
    let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());

    let base_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"a.txt", blob_v1)]);
    let sig = gix::actor::Signature {
        name: "Tester".into(),
        email: "tester@example.invalid".into(),
        time: gix::date::Time::new(1_700_000_000, 0),
    };
    let head_commit = repo
        .commit_as(
            sig.to_ref(&mut Default::default()),
            sig.to_ref(&mut Default::default()),
            "HEAD",
            "base\n",
            base_tree,
            gix::commit::NO_PARENT_IDS,
        )
        .unwrap()
        .detach();

    fs::write(repo_dir.join("a.txt"), b"v1\n").unwrap();
    let mut idx_state = gix::index::State::new(repo.object_hash());
    idx_state.dangerously_push_entry(
        Stat::default(),
        blob_v1,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"a.txt"),
    );
    idx_state.sort_entries();
    let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
    idx_file
        .write(Default::default(), Default::default())
        .unwrap();

    let env = test_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    let malformed_trees = [
        // Empty `.git` directory (tree-only change).
        write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"40000", b".git", empty_tree),
                (b"100644", b"a.txt", blob_v1),
            ],
        ),
        // Raw blob name containing '/'.
        write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"100644", b"a.txt", blob_v1),
                (b"100644", b"foo/bar", blob_evil),
            ],
        ),
        // Noncanonical raw blob mode.
        write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"100644", b"a.txt", blob_v1),
                (b"100664", b"b.txt", blob_evil),
            ],
        ),
    ];

    for bad_tree in malformed_trees {
        assert!(sparse_checkout_trees(&opened, base_tree, bad_tree).is_err());

        let bad_commit = opened
            .repo
            .write_object(&gix::objs::Commit {
                tree: bad_tree,
                parents: [head_commit].into(),
                author: sig.clone(),
                committer: sig.clone(),
                encoding: None,
                message: "bad\n".into(),
                extra_headers: Vec::new(),
            })
            .unwrap()
            .detach();
        assert!(merge_clean_into_index(&opened, bad_commit).is_err());
        assert!(
            !opened.git_dir.join("MERGE_HEAD").exists(),
            "MERGE_HEAD must not be written when preflight rejects a malformed tree"
        );
        assert!(!repo_dir.join("foo").exists());
        assert!(!repo_dir.join("b.txt").exists());
        let idx = opened.repo.open_index().unwrap();
        assert_eq!(idx.entries().len(), 1);
        assert_eq!(idx.entries()[0].path(&idx), BStr::new(b"a.txt"));
    }

    // Also verify a 3-way merge that synthesizes a new merged blob in RAM
    // refuses to persist that blob or MERGE_HEAD when the merged tree
    // introduces a protected `.git` subtree.
    let base_lines = repo.write_blob(b"1\n2\n3\n4\n5\n6\n7\n").unwrap().detach();
    let our_lines = repo
        .write_blob(b"ours\n1\n2\n3\n4\n5\n6\n7\n")
        .unwrap()
        .detach();
    let their_lines = repo
        .write_blob(b"1\n2\n3\n4\n5\n6\n7\ntheirs\n")
        .unwrap()
        .detach();
    let expected_merged_blob = gix::objs::compute_hash(
        opened.repo.object_hash(),
        gix::objs::Kind::Blob,
        b"ours\n1\n2\n3\n4\n5\n6\n7\ntheirs\n",
    )
    .unwrap();
    let base_3way_tree = write_raw_tree_bytes(&opened.repo, &[(b"100644", b"a.txt", base_lines)]);
    let base_3way_commit = opened
        .repo
        .commit_as(
            sig.to_ref(&mut Default::default()),
            sig.to_ref(&mut Default::default()),
            "HEAD",
            "3way base\n",
            base_3way_tree,
            [head_commit],
        )
        .unwrap()
        .detach();
    let our_3way_tree = write_raw_tree_bytes(&opened.repo, &[(b"100644", b"a.txt", our_lines)]);
    opened
        .repo
        .commit_as(
            sig.to_ref(&mut Default::default()),
            sig.to_ref(&mut Default::default()),
            "HEAD",
            "ours\n",
            our_3way_tree,
            [base_3way_commit],
        )
        .unwrap();
    fs::write(repo_dir.join("a.txt"), b"ours\n1\n2\n3\n4\n5\n6\n7\n").unwrap();
    let mut idx_3way = gix::index::State::new(opened.repo.object_hash());
    idx_3way.dangerously_push_entry(
        Stat::default(),
        our_lines,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"a.txt"),
    );
    idx_3way.sort_entries();
    let mut idx_file_3way = gix::index::File::from_state(idx_3way, opened.repo.index_path());
    idx_file_3way
        .write(Default::default(), Default::default())
        .unwrap();

    let inner_dotgit = write_raw_tree_bytes(&opened.repo, &[(b"100644", b"config", blob_evil)]);
    let sub_with_dotgit = write_raw_tree_bytes(&opened.repo, &[(b"40000", b".git", inner_dotgit)]);
    let their_3way_tree = write_raw_tree_bytes(
        &opened.repo,
        &[
            (b"100644", b"a.txt", their_lines),
            (b"40000", b"sub", sub_with_dotgit),
        ],
    );
    let their_3way_commit = opened
        .repo
        .write_object(&gix::objs::Commit {
            tree: their_3way_tree,
            parents: [base_3way_commit].into(),
            author: sig.clone(),
            committer: sig.clone(),
            encoding: None,
            message: "theirs\n".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();
    let opened_3way = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    assert!(merge_clean_into_index(&opened_3way, their_3way_commit).is_err());
    assert!(
        opened_3way
            .repo
            .try_find_object(expected_merged_blob)
            .unwrap()
            .is_none(),
        "newly merged blob must stay quarantined in memory when malformed tree preflight fails"
    );
    assert!(!opened_3way.git_dir.join("MERGE_HEAD").exists());
}

#[test]
fn deep_in_memory_tree_traversals_do_not_overflow_stack() {
    const DEPTH: usize = 3_000;

    let handle = std::thread::Builder::new()
        .name("deep-tree-traversal".to_string())
        .stack_size(1024 * 1024)
        .spawn(|| {
            let tmp = tempfile::TempDir::new().unwrap();
            let mut repo = gix::init(tmp.path().join("repo")).unwrap();
            repo.objects.enable_object_memory();

            let protect = test_protect_options();
            let root_attr =
                ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt text\n").unwrap();
            let deep_attr =
                ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt eol=lf\n").unwrap();
            let blob_v1 = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"v1\n").unwrap();
            let blob_v2 = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"v2\n").unwrap();

            let mut before_id = write_raw_tree_bytes(
                &repo,
                &[
                    (b"100644", b".gitattributes", deep_attr),
                    (b"100644", b"leaf.txt", blob_v1),
                ],
            );
            let mut after_id = write_raw_tree_bytes(
                &repo,
                &[
                    (b"100644", b".gitattributes", deep_attr),
                    (b"100644", b"leaf.txt", blob_v2),
                ],
            );
            for level in (0..DEPTH).rev() {
                if level == 0 {
                    before_id = write_raw_tree_bytes(
                        &repo,
                        &[
                            (b"100644", b".gitattributes", root_attr),
                            (b"40000", b"d", before_id),
                        ],
                    );
                    after_id = write_raw_tree_bytes(
                        &repo,
                        &[
                            (b"100644", b".gitattributes", root_attr),
                            (b"40000", b"d", after_id),
                        ],
                    );
                } else {
                    before_id = write_raw_tree_bytes(&repo, &[(b"40000", b"d", before_id)]);
                    after_id = write_raw_tree_bytes(&repo, &[(b"40000", b"d", after_id)]);
                }
            }

            let mut deep_dir = BString::new(Vec::with_capacity(DEPTH * 2));
            for i in 0..DEPTH {
                if i > 0 {
                    deep_dir.push(b'/');
                }
                deep_dir.push(b'd');
            }
            let deep_leaf = join_entry_path(deep_dir.as_bstr(), BStr::new(b"leaf.txt"));
            let deep_attr_path = join_entry_path(deep_dir.as_bstr(), BStr::new(b".gitattributes"));

            // 1. Explicit-state tree diff.
            let diff = diff_tree_entries(&repo, before_id, after_id, protect).unwrap();
            assert_eq!(diff.len(), 1);
            let leaf_diff = diff.get(&deep_leaf).unwrap();
            assert_eq!(
                leaf_diff.before,
                Some(TreeEntry {
                    id: blob_v1,
                    mode: Mode::FILE,
                })
            );
            assert_eq!(
                leaf_diff.after,
                Some(TreeEntry {
                    id: blob_v2,
                    mode: Mode::FILE,
                })
            );

            // 2. Explicit-state staged-baseline comparison.
            let mut clean_idx = gix::index::State::new(repo.object_hash());
            clean_idx.dangerously_push_entry(
                Stat::default(),
                root_attr,
                Flags::empty(),
                Mode::FILE,
                BStr::new(b".gitattributes"),
            );
            clean_idx.dangerously_push_entry(
                Stat::default(),
                deep_attr,
                Flags::empty(),
                Mode::FILE,
                deep_attr_path.as_bstr(),
            );
            clean_idx.dangerously_push_entry(
                Stat::default(),
                blob_v1,
                Flags::empty(),
                Mode::FILE,
                deep_leaf.as_bstr(),
            );
            clean_idx.sort_entries();
            check_staged_vs_baseline(&repo, before_id, &clean_idx, Some(&diff), protect).unwrap();

            let mut dirty_idx = gix::index::State::new(repo.object_hash());
            dirty_idx.dangerously_push_entry(
                Stat::default(),
                root_attr,
                Flags::empty(),
                Mode::FILE,
                BStr::new(b".gitattributes"),
            );
            dirty_idx.dangerously_push_entry(
                Stat::default(),
                deep_attr,
                Flags::empty(),
                Mode::FILE,
                deep_attr_path.as_bstr(),
            );
            dirty_idx.dangerously_push_entry(
                Stat::default(),
                blob_v2,
                Flags::empty(),
                Mode::FILE,
                deep_leaf.as_bstr(),
            );
            dirty_idx.sort_entries();
            assert_eq!(
                check_staged_vs_baseline(&repo, before_id, &dirty_idx, None, protect),
                Err(SparseMergeError::StagedConflict(
                    deep_leaf.to_str_lossy().into_owned()
                ))
            );

            // 3. Iterative target-ancestor lookup and `.gitattributes` index build.
            let mut cache = TreeLookupCache::new(&repo, after_id, protect);
            assert_eq!(
                cache.lookup_leaf(deep_leaf.as_bstr()).unwrap(),
                Some(TreeEntry {
                    id: blob_v2,
                    mode: Mode::FILE,
                })
            );
            let attr_idx = cache
                .build_attr_index([deep_leaf.as_bstr()], false)
                .unwrap();
            let attrs: Vec<(BString, gix::ObjectId)> = attr_idx
                .entries()
                .iter()
                .map(|e| (e.path(&attr_idx).to_owned(), e.id))
                .collect();
            assert_eq!(
                attrs,
                vec![
                    (BString::from(".gitattributes"), root_attr),
                    (deep_attr_path, deep_attr),
                ]
            );
        })
        .unwrap();

    handle.join().unwrap();
}

struct WideSparseFixture {
    _tmp: tempfile::TempDir,
    repo_dir: std::path::PathBuf,
    env: crate::discovery::DiscoveryEnv,
    tree_id: gix::ObjectId,
    file_blob: gix::ObjectId,
    untouched_blob: gix::ObjectId,
    wide_entry_count: usize,
}

fn build_wide_sparse_fixture(file_count: usize, initially_omitted: bool) -> WideSparseFixture {
    use gix::objs::tree::Entry as TreeEntryObj;

    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let repo = gix::init(&repo_dir).unwrap();

    let file_blob = repo.write_blob(b"line1\nline2\n").unwrap().detach();
    let attrs_blob = repo.write_blob(b"*.txt text eol=crlf\n").unwrap().detach();
    let untouched_blob = repo.write_blob(b"untouched\n").unwrap().detach();
    // Deliberately missing subtree OID: reading it would fail.
    let missing_subtree_oid = gix::ObjectId::Sha1([0xde; 20]);

    let mut wide_entries = Vec::with_capacity(file_count + 1);
    wide_entries.push(TreeEntryObj {
        mode: EntryKind::Blob.into(),
        filename: ".gitattributes".into(),
        oid: attrs_blob,
    });
    for i in 0..file_count {
        wide_entries.push(TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: format!("file_{i:04}.txt").into(),
            oid: file_blob,
        });
    }
    let wide_entry_count = wide_entries.len();
    let wide_tree = write_raw_tree(&repo, wide_entries);
    let tree_id = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "untouched".into(),
                oid: missing_subtree_oid,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "wide".into(),
                oid: wide_tree,
            },
        ],
    );

    let git_dir = repo.git_dir();
    let mut config = fs::read_to_string(git_dir.join("config")).unwrap();
    config.push_str("\n[core]\n\tsparseCheckout = true\n\tsparseCheckoutCone = true\n");
    fs::write(git_dir.join("config"), config).unwrap();
    fs::create_dir_all(git_dir.join("info")).unwrap();

    let mut idx_state = gix::index::State::new(repo.object_hash());
    idx_state.dangerously_push_entry(
        Stat::default(),
        untouched_blob,
        Flags::SKIP_WORKTREE | Flags::EXTENDED,
        Mode::FILE,
        BStr::new(b"untouched/deep.txt"),
    );

    let wide_flags = if initially_omitted {
        Flags::SKIP_WORKTREE | Flags::EXTENDED
    } else {
        Flags::empty()
    };
    if !initially_omitted {
        fs::create_dir_all(repo_dir.join("wide")).unwrap();
        fs::write(
            repo_dir.join("wide/.gitattributes"),
            b"*.txt text eol=crlf\n",
        )
        .unwrap();
    }
    idx_state.dangerously_push_entry(
        Stat::default(),
        attrs_blob,
        wide_flags,
        Mode::FILE,
        BStr::new(b"wide/.gitattributes"),
    );
    for i in 0..file_count {
        let rel = format!("wide/file_{i:04}.txt");
        if !initially_omitted {
            fs::write(repo_dir.join(&rel), b"line1\r\nline2\r\n").unwrap();
        }
        idx_state.dangerously_push_entry(
            Stat::default(),
            file_blob,
            wide_flags,
            Mode::FILE,
            BStr::new(rel.as_bytes()),
        );
    }
    idx_state.sort_entries();
    let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
    idx_file
        .write(Default::default(), Default::default())
        .unwrap();

    let env = test_env(tmp.path());
    WideSparseFixture {
        _tmp: tmp,
        repo_dir,
        env,
        tree_id,
        file_blob,
        untouched_blob,
        wide_entry_count,
    }
}

#[test]
fn plan_sparse_transition_wide_expansion_scales_subquadratically() {
    use crate::discovery::{OpenHooks, open_fail_closed};

    let run_expansion = |file_count: usize| -> TreeLookupStats {
        let fx = build_wide_sparse_fixture(file_count, true);
        fs::write(
            fx.repo_dir.join(".git/info/sparse-checkout"),
            b"/*\n!/*/\n/wide/\n",
        )
        .unwrap();
        let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
        let current_index = opened.repo.open_index().unwrap();
        let plan = plan_sparse_transition(
            &opened,
            &opened.repo,
            &fx.repo_dir,
            fx.tree_id,
            fx.tree_id,
            &current_index,
            false,
        )
        .unwrap();
        let stats = plan.lookup_stats;

        // Only root (2 entries) and `wide` (file_count + 1 entries) are read and decoded once.
        assert_eq!(stats.tree_reads, 2);
        assert_eq!(stats.decoded_entries, 2 + fx.wide_entry_count);

        apply_sparse_plan(&opened, &fx.repo_dir, &current_index, &plan).unwrap();

        // Verify `.gitattributes` (eol=crlf), materialized files, untouched subtree, and flags.
        assert_eq!(
            fs::read(fx.repo_dir.join("wide/file_0000.txt")).unwrap(),
            b"line1\r\nline2\r\n"
        );
        assert_eq!(
            fs::read(
                fx.repo_dir
                    .join(format!("wide/file_{:04}.txt", file_count - 1))
            )
            .unwrap(),
            b"line1\r\nline2\r\n"
        );
        assert!(!fx.repo_dir.join("untouched").exists());

        let updated_idx = opened.repo.open_index().unwrap();
        let expanded = updated_idx
            .entry_by_path(BStr::new(b"wide/file_0000.txt"))
            .unwrap();
        assert_eq!(expanded.id, fx.file_blob);
        assert!(!expanded.flags.contains(Flags::SKIP_WORKTREE));
        let omitted = updated_idx
            .entry_by_path(BStr::new(b"untouched/deep.txt"))
            .unwrap();
        assert_eq!(omitted.id, fx.untouched_blob);
        assert!(omitted.flags.contains(Flags::SKIP_WORKTREE));

        stats
    };

    let small = run_expansion(64);
    let large = run_expansion(512);

    // Scaling N by 8x would grow quadratic scans by ~64x; cached decoded
    // lookups keep decodes linear (~8x) and comparisons O(N log N) (<16x).
    assert!(
        large.decoded_entries < small.decoded_entries * 9,
        "decoded_entries grew superlinearly: small={small:?}, large={large:?}"
    );
    assert!(
        large.lookup_comparisons < small.lookup_comparisons * 16,
        "lookup_comparisons grew quadratically: small={small:?}, large={large:?}"
    );
}

#[test]
fn plan_sparse_transition_wide_contraction_avoids_quadratic_tree_decoding() {
    use crate::discovery::{OpenHooks, open_fail_closed};

    let file_count = 256;
    let fx = build_wide_sparse_fixture(file_count, false);
    fs::write(fx.repo_dir.join(".git/info/sparse-checkout"), b"/*\n!/*/\n").unwrap();

    let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
    let current_index = opened.repo.open_index().unwrap();
    let plan = plan_sparse_transition(
        &opened,
        &opened.repo,
        &fx.repo_dir,
        fx.tree_id,
        fx.tree_id,
        &current_index,
        false,
    )
    .unwrap();

    assert_eq!(plan.lookup_stats.tree_reads, 2);
    assert_eq!(plan.lookup_stats.decoded_entries, 2 + fx.wide_entry_count);
    // Binary search over ~257 entries uses at most ~10 comparisons per lookup.
    assert!(
        plan.lookup_stats.lookup_comparisons <= fx.wide_entry_count * 12,
        "unexpected lookup comparison count during wide contraction: {:?}",
        plan.lookup_stats
    );

    apply_sparse_plan(&opened, &fx.repo_dir, &current_index, &plan).unwrap();
    assert!(!fx.repo_dir.join("wide").exists());
    assert!(!fx.repo_dir.join("untouched").exists());

    let updated_idx = opened.repo.open_index().unwrap();
    let contracted = updated_idx
        .entry_by_path(BStr::new(b"wide/file_0000.txt"))
        .unwrap();
    assert!(contracted.flags.contains(Flags::SKIP_WORKTREE));
    let omitted = updated_idx
        .entry_by_path(BStr::new(b"untouched/deep.txt"))
        .unwrap();
    assert!(omitted.flags.contains(Flags::SKIP_WORKTREE));
}

#[test]
fn tree_lookup_cache_wide_sibling_dirs_for_attributes_scales_subquadratically() {
    use gix::objs::tree::Entry as TreeEntryObj;

    let run_sibling_attrs = |dir_count: usize| -> TreeLookupStats {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = gix::init(tmp.path().join("repo")).unwrap();
        repo.objects.enable_object_memory();

        let file_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"body\n").unwrap();
        let root_attr = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt text\n").unwrap();
        let parent_attr =
            ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt eol=lf\n").unwrap();
        let child_attr =
            ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt -text\n").unwrap();
        let upper_attr =
            ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt binary\n").unwrap();
        let missing_subtree_oid = gix::ObjectId::Sha1([0xef; 20]);

        let mut sibling_entries = Vec::with_capacity(dir_count + 2);
        sibling_entries.push(TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: ".gitattributes".into(),
            oid: parent_attr,
        });
        sibling_entries.push(TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: "untouched".into(),
            oid: missing_subtree_oid,
        });

        let mut paths = Vec::with_capacity(dir_count);
        for i in 0..dir_count {
            let mut child_entries = vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "leaf.txt".into(),
                oid: file_blob,
            }];
            if i == 0 {
                child_entries.push(TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: ".gitattributes".into(),
                    oid: child_attr,
                });
            } else if i == 1 {
                child_entries.push(TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: ".GITATTRIBUTES".into(),
                    oid: upper_attr,
                });
            }
            let child_tree = write_raw_tree(&repo, child_entries);
            let dir_name = format!("d_{i:04}");
            paths.push(BString::from(format!("siblings/{dir_name}/leaf.txt")));
            sibling_entries.push(TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: dir_name.into(),
                oid: child_tree,
            });
        }

        let sibling_entry_count = sibling_entries.len();
        let siblings_tree = write_raw_tree(&repo, sibling_entries);
        let root_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: ".gitattributes".into(),
                    oid: root_attr,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "siblings".into(),
                    oid: siblings_tree,
                },
            ],
        );

        // Case-sensitive attribute lookup.
        let mut cache = TreeLookupCache::new(&repo, root_tree, test_protect_options());
        let exact_idx = cache
            .build_attr_index(paths.iter().map(|p| p.as_bstr()), false)
            .unwrap();
        let exact_attrs: Vec<(BString, gix::ObjectId)> = exact_idx
            .entries()
            .iter()
            .map(|e| (e.path(&exact_idx).to_owned(), e.id))
            .collect();
        assert_eq!(
            exact_attrs,
            vec![
                (BString::from(".gitattributes"), root_attr),
                (BString::from("siblings/.gitattributes"), parent_attr),
                (BString::from("siblings/d_0000/.gitattributes"), child_attr),
            ]
        );
        let stats = cache.stats;
        // Distinct visited tree OIDs: root (2), siblings (sibling_entry_count),
        // d_0000 (2), d_0001 (2), and one shared OID reused by d_0002.. (1).
        assert_eq!(stats.tree_reads, 5);
        assert_eq!(stats.decoded_entries, 2 + sibling_entry_count + 5);

        // Case-insensitive attribute lookup reuses cached decoded dirs with zero extra decodes.
        let fold_idx = cache
            .build_attr_index(paths.iter().map(|p| p.as_bstr()), true)
            .unwrap();
        let fold_attrs: Vec<(BString, gix::ObjectId)> = fold_idx
            .entries()
            .iter()
            .map(|e| (e.path(&fold_idx).to_owned(), e.id))
            .collect();
        assert_eq!(
            fold_attrs,
            vec![
                (BString::from(".gitattributes"), root_attr),
                (BString::from("siblings/.gitattributes"), parent_attr),
                (BString::from("siblings/d_0000/.gitattributes"), child_attr),
                (BString::from("siblings/d_0001/.GITATTRIBUTES"), upper_attr),
            ]
        );
        assert_eq!(cache.stats.tree_reads, stats.tree_reads);
        assert_eq!(cache.stats.decoded_entries, stats.decoded_entries);

        stats
    };

    let small = run_sibling_attrs(32);
    let large = run_sibling_attrs(256);

    assert!(
        large.decoded_entries < small.decoded_entries * 9,
        "sibling dir decoded_entries grew superlinearly: small={small:?}, large={large:?}"
    );
    assert!(
        large.lookup_comparisons < small.lookup_comparisons * 16,
        "sibling dir lookup_comparisons grew quadratically: small={small:?}, large={large:?}"
    );
}

#[test]
fn tree_lookup_cache_preserves_exact_case_and_file_dir_distinction() {
    use gix::objs::tree::Entry as TreeEntryObj;

    let tmp = tempfile::TempDir::new().unwrap();
    let mut repo = gix::init(tmp.path().join("repo")).unwrap();
    repo.objects.enable_object_memory();

    let upper_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"UPPER\n").unwrap();
    let lower_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"lower\n").unwrap();
    let child_tree = write_raw_tree(
        &repo,
        vec![TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: "inside.txt".into(),
            oid: lower_blob,
        }],
    );
    let root_tree = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "Case.txt".into(),
                oid: upper_blob,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "case.txt".into(),
                oid: lower_blob,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "dir".into(),
                oid: child_tree,
            },
        ],
    );

    let mut cache = TreeLookupCache::new(&repo, root_tree, test_protect_options());
    assert_eq!(
        cache.lookup_leaf(BStr::new(b"Case.txt")).unwrap(),
        Some(TreeEntry {
            id: upper_blob,
            mode: Mode::FILE,
        })
    );
    assert_eq!(
        cache.lookup_leaf(BStr::new(b"case.txt")).unwrap(),
        Some(TreeEntry {
            id: lower_blob,
            mode: Mode::FILE,
        })
    );
    assert_eq!(cache.lookup_leaf(BStr::new(b"CASE.TXT")).unwrap(), None);
    // Directory entry is not returned as a leaf; file entry is not traversed as a directory.
    assert_eq!(cache.lookup_leaf(BStr::new(b"dir")).unwrap(), None);
    assert_eq!(
        cache.lookup_leaf(BStr::new(b"case.txt/nested")).unwrap(),
        None
    );
    assert_eq!(
        cache.lookup_leaf(BStr::new(b"dir/inside.txt")).unwrap(),
        Some(TreeEntry {
            id: lower_blob,
            mode: Mode::FILE,
        })
    );
    assert_eq!(cache.stats.tree_reads, 2);
    assert_eq!(cache.stats.decoded_entries, 4);
}

#[test]
fn tree_lookup_cache_wide_shared_tree_decodes_once_per_oid_across_logical_paths() {
    use gix::objs::tree::Entry as TreeEntryObj;

    const DIR_COUNT: usize = 128;
    const LEAF_COUNT: usize = 256;

    let tmp = tempfile::TempDir::new().unwrap();
    let mut repo = gix::init(tmp.path().join("repo")).unwrap();
    repo.objects.enable_object_memory();

    let root_attr = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt text\n").unwrap();
    let group_attr = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt eol=lf\n").unwrap();
    let shared_attr =
        ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt eol=crlf\n").unwrap();
    let upper_attr = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt binary\n").unwrap();
    let exec_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"#!/bin/sh\n").unwrap();
    let file_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"payload\n").unwrap();
    let inner_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"inner\n").unwrap();
    // Deliberately missing subtree OIDs: touching any of them would fail.
    let missing_root_sub = gix::ObjectId::Sha1([0xd1; 20]);
    let missing_group_sub = gix::ObjectId::Sha1([0xd2; 20]);
    let missing_shared_sub = gix::ObjectId::Sha1([0xd3; 20]);

    let inner_entries = vec![TreeEntryObj {
        mode: EntryKind::Blob.into(),
        filename: "inner.txt".into(),
        oid: inner_blob,
    }];
    let inner_entry_count = inner_entries.len();
    let inner_tree = write_raw_tree(&repo, inner_entries);

    let mut shared_entries = Vec::with_capacity(LEAF_COUNT + 4);
    shared_entries.push(TreeEntryObj {
        mode: EntryKind::Blob.into(),
        filename: ".gitattributes".into(),
        oid: shared_attr,
    });
    shared_entries.push(TreeEntryObj {
        mode: EntryKind::Blob.into(),
        filename: ".GITATTRIBUTES".into(),
        oid: upper_attr,
    });
    shared_entries.push(TreeEntryObj {
        mode: EntryKind::Tree.into(),
        filename: "nested".into(),
        oid: inner_tree,
    });
    shared_entries.push(TreeEntryObj {
        mode: EntryKind::Tree.into(),
        filename: "untouched_child".into(),
        oid: missing_shared_sub,
    });
    for i in 0..LEAF_COUNT {
        let (mode, oid) = if i == 0 {
            (EntryKind::BlobExecutable.into(), exec_blob)
        } else {
            (EntryKind::Blob.into(), file_blob)
        };
        shared_entries.push(TreeEntryObj {
            mode,
            filename: format!("leaf_{i:04}.txt").into(),
            oid,
        });
    }
    let shared_entry_count = shared_entries.len();
    let shared_tree = write_raw_tree(&repo, shared_entries);

    let mut group_entries = Vec::with_capacity(DIR_COUNT + 2);
    group_entries.push(TreeEntryObj {
        mode: EntryKind::Blob.into(),
        filename: ".gitattributes".into(),
        oid: group_attr,
    });
    group_entries.push(TreeEntryObj {
        mode: EntryKind::Tree.into(),
        filename: "untouched_sibling".into(),
        oid: missing_group_sub,
    });
    for i in 0..DIR_COUNT {
        group_entries.push(TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: format!("d_{i:04}").into(),
            oid: shared_tree,
        });
    }
    let group_entry_count = group_entries.len();
    let group_tree = write_raw_tree(&repo, group_entries);

    let root_entries = vec![
        TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: ".gitattributes".into(),
            oid: root_attr,
        },
        TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: "group".into(),
            oid: group_tree,
        },
        TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: "untouched".into(),
            oid: missing_root_sub,
        },
    ];
    let root_entry_count = root_entries.len();
    let root_tree = write_raw_tree(&repo, root_entries);

    let mut cache = TreeLookupCache::new(&repo, root_tree, test_protect_options());

    // 1. Leaf lookups across all DIR_COUNT logical directories referencing `shared_tree`.
    let mut attr_paths = Vec::with_capacity(DIR_COUNT);
    for i in 0..DIR_COUNT {
        let leaf_idx = i % LEAF_COUNT;
        let leaf_path = BString::from(format!("group/d_{i:04}/leaf_{leaf_idx:04}.txt"));
        let expected = if leaf_idx == 0 {
            TreeEntry {
                id: exec_blob,
                mode: Mode::FILE_EXECUTABLE,
            }
        } else {
            TreeEntry {
                id: file_blob,
                mode: Mode::FILE,
            }
        };
        assert_eq!(
            cache.lookup_leaf(leaf_path.as_bstr()).unwrap(),
            Some(expected)
        );
        let missing_leaf = BString::from(format!("group/d_{i:04}/no_such_file.txt"));
        assert_eq!(cache.lookup_leaf(missing_leaf.as_bstr()).unwrap(), None);
        let dir_as_leaf = BString::from(format!("group/d_{i:04}/nested"));
        assert_eq!(cache.lookup_leaf(dir_as_leaf.as_bstr()).unwrap(), None);
        attr_paths.push(leaf_path);
    }

    // Only 3 distinct tree OIDs (`root`, `group`, `shared_tree`) were read and decoded.
    assert_eq!(cache.stats.tree_reads, 3);
    assert_eq!(
        cache.stats.decoded_entries,
        root_entry_count + group_entry_count + shared_entry_count
    );

    // 2. Attribute index at every logical path (case-sensitive and case-insensitive)
    //    reuses the single decoded `shared_tree` with zero extra reads/decodes.
    let exact_idx = cache
        .build_attr_index(attr_paths.iter().map(|p| p.as_bstr()), false)
        .unwrap();
    let exact_attrs: Vec<(BString, gix::ObjectId)> = exact_idx
        .entries()
        .iter()
        .map(|e| (e.path(&exact_idx).to_owned(), e.id))
        .collect();
    let mut expected_exact = Vec::with_capacity(DIR_COUNT + 2);
    expected_exact.push((BString::from(".gitattributes"), root_attr));
    expected_exact.push((BString::from("group/.gitattributes"), group_attr));
    for i in 0..DIR_COUNT {
        expected_exact.push((
            BString::from(format!("group/d_{i:04}/.gitattributes")),
            shared_attr,
        ));
    }
    assert_eq!(exact_attrs, expected_exact);
    assert_eq!(cache.stats.tree_reads, 3);
    assert_eq!(
        cache.stats.decoded_entries,
        root_entry_count + group_entry_count + shared_entry_count
    );

    let fold_idx = cache
        .build_attr_index(attr_paths.iter().map(|p| p.as_bstr()), true)
        .unwrap();
    let fold_attrs: Vec<(BString, gix::ObjectId)> = fold_idx
        .entries()
        .iter()
        .map(|e| (e.path(&fold_idx).to_owned(), e.id))
        .collect();
    let mut expected_fold = Vec::with_capacity(DIR_COUNT * 2 + 2);
    expected_fold.push((BString::from(".gitattributes"), root_attr));
    expected_fold.push((BString::from("group/.gitattributes"), group_attr));
    for i in 0..DIR_COUNT {
        expected_fold.push((
            BString::from(format!("group/d_{i:04}/.GITATTRIBUTES")),
            upper_attr,
        ));
        expected_fold.push((
            BString::from(format!("group/d_{i:04}/.gitattributes")),
            shared_attr,
        ));
    }
    assert_eq!(fold_attrs, expected_fold);
    assert_eq!(cache.stats.tree_reads, 3);
    assert_eq!(
        cache.stats.decoded_entries,
        root_entry_count + group_entry_count + shared_entry_count
    );

    // 3. Nested shared subtree (`group/d_{i:04}/nested/inner.txt`) decodes `inner_tree`
    //    only once across all DIR_COUNT logical paths.
    for i in 0..DIR_COUNT {
        let nested_path = BString::from(format!("group/d_{i:04}/nested/inner.txt"));
        assert_eq!(
            cache.lookup_leaf(nested_path.as_bstr()).unwrap(),
            Some(TreeEntry {
                id: inner_blob,
                mode: Mode::FILE,
            })
        );
    }
    assert_eq!(cache.stats.tree_reads, 4);
    assert_eq!(
        cache.stats.decoded_entries,
        root_entry_count + group_entry_count + shared_entry_count + inner_entry_count
    );
    // Binary search comparisons stay O(DIR_COUNT * (log(DIR_COUNT) + log(LEAF_COUNT))).
    assert!(
        cache.stats.lookup_comparisons <= DIR_COUNT * 64,
        "unexpected comparison count across shared tree lookups: {:?}",
        cache.stats
    );
}

#[test]
fn plan_sparse_transition_wide_shared_trees_decodes_once_per_oid() {
    use crate::discovery::{OpenHooks, open_fail_closed};
    use gix::objs::tree::Entry as TreeEntryObj;

    const DIR_COUNT: usize = 64;
    const LEAF_COUNT: usize = 128;

    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let repo = gix::init(&repo_dir).unwrap();

    let file_blob = repo.write_blob(b"line1\nline2\n").unwrap().detach();
    let attrs_blob = repo.write_blob(b"*.txt text eol=crlf\n").unwrap().detach();
    let untouched_blob = repo.write_blob(b"untouched\n").unwrap().detach();
    let missing_root_sub = gix::ObjectId::Sha1([0xe1; 20]);
    let missing_child_sub = gix::ObjectId::Sha1([0xe2; 20]);

    let mut shared_entries = Vec::with_capacity(LEAF_COUNT + 2);
    shared_entries.push(TreeEntryObj {
        mode: EntryKind::Blob.into(),
        filename: ".gitattributes".into(),
        oid: attrs_blob,
    });
    shared_entries.push(TreeEntryObj {
        mode: EntryKind::Tree.into(),
        filename: "untouched_child".into(),
        oid: missing_child_sub,
    });
    for i in 0..LEAF_COUNT {
        shared_entries.push(TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: format!("file_{i:04}.txt").into(),
            oid: file_blob,
        });
    }
    let shared_entry_count = shared_entries.len();
    let shared_tree = write_raw_tree(&repo, shared_entries);

    let mut group_entries = Vec::with_capacity(DIR_COUNT);
    for i in 0..DIR_COUNT {
        group_entries.push(TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: format!("d_{i:04}").into(),
            oid: shared_tree,
        });
    }
    let group_entry_count = group_entries.len();
    let group_tree = write_raw_tree(&repo, group_entries);

    let root_tree = write_raw_tree(
        &repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "group".into(),
                oid: group_tree,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "untouched".into(),
                oid: missing_root_sub,
            },
        ],
    );

    let git_dir = repo.git_dir();
    let mut config = fs::read_to_string(git_dir.join("config")).unwrap();
    config.push_str("\n[core]\n\tsparseCheckout = true\n\tsparseCheckoutCone = true\n");
    fs::write(git_dir.join("config"), config).unwrap();
    fs::create_dir_all(git_dir.join("info")).unwrap();
    fs::write(git_dir.join("info/sparse-checkout"), b"/*\n!/*/\n/group/\n").unwrap();

    let mut idx_state = gix::index::State::new(repo.object_hash());
    idx_state.dangerously_push_entry(
        Stat::default(),
        untouched_blob,
        Flags::SKIP_WORKTREE | Flags::EXTENDED,
        Mode::FILE,
        BStr::new(b"untouched/deep.txt"),
    );
    for i in 0..DIR_COUNT {
        let attr_rel = format!("group/d_{i:04}/.gitattributes");
        let file_rel = format!("group/d_{i:04}/file_0000.txt");
        idx_state.dangerously_push_entry(
            Stat::default(),
            attrs_blob,
            Flags::SKIP_WORKTREE | Flags::EXTENDED,
            Mode::FILE,
            BStr::new(attr_rel.as_bytes()),
        );
        idx_state.dangerously_push_entry(
            Stat::default(),
            file_blob,
            Flags::SKIP_WORKTREE | Flags::EXTENDED,
            Mode::FILE,
            BStr::new(file_rel.as_bytes()),
        );
    }
    idx_state.sort_entries();
    let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
    idx_file
        .write(Default::default(), Default::default())
        .unwrap();

    let env = test_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let current_index = opened.repo.open_index().unwrap();
    let plan = plan_sparse_transition(
        &opened,
        &opened.repo,
        &repo_dir,
        root_tree,
        root_tree,
        &current_index,
        false,
    )
    .unwrap();

    // Only `root` (2), `group` (DIR_COUNT), and `shared_tree` (LEAF_COUNT + 2)
    // are read and decoded once across all DIR_COUNT logical directories.
    assert_eq!(plan.lookup_stats.tree_reads, 3);
    assert_eq!(
        plan.lookup_stats.decoded_entries,
        2 + group_entry_count + shared_entry_count
    );

    apply_sparse_plan(&opened, &repo_dir, &current_index, &plan).unwrap();

    let updated_idx = opened.repo.open_index().unwrap();
    for i in 0..DIR_COUNT {
        let rel = format!("group/d_{i:04}/file_0000.txt");
        assert_eq!(
            fs::read(repo_dir.join(&rel)).unwrap(),
            b"line1\r\nline2\r\n",
            "shared .gitattributes must apply at logical path {rel}"
        );
        let entry = updated_idx
            .entry_by_path(BStr::new(rel.as_bytes()))
            .unwrap();
        assert_eq!(entry.id, file_blob);
        assert!(!entry.flags.contains(Flags::SKIP_WORKTREE));
    }
    assert!(!repo_dir.join("untouched").exists());
    let omitted = updated_idx
        .entry_by_path(BStr::new(b"untouched/deep.txt"))
        .unwrap();
    assert_eq!(omitted.id, untouched_blob);
    assert!(omitted.flags.contains(Flags::SKIP_WORKTREE));
}

#[test]
fn tree_lookup_cache_shared_tree_preserves_path_specific_validation_and_diagnostics() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut repo = gix::init(tmp.path().join("repo")).unwrap();
    repo.objects.enable_object_memory();

    let protect = test_protect_options();
    let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"hello\n").unwrap();

    // 1. A shared tree OID containing valid and malformed entries referenced at
    //    two valid logical directories must emit path-specific diagnostics for each.
    let shared_with_bad_entries = write_raw_tree_bytes(
        &repo,
        &[
            (b"0100644", b".gitattributes", blob),
            (b"120000", b".gitmodules", blob),
            (b"0100644", b"bad_mode.txt", blob),
            (b"100644", b"ok.txt", blob),
        ],
    );
    let root_a = write_raw_tree_bytes(
        &repo,
        &[
            (b"40000", b"dir_a", shared_with_bad_entries),
            (b"40000", b"dir_b", shared_with_bad_entries),
        ],
    );

    let mut cache_a = TreeLookupCache::new(&repo, root_a, protect);
    assert_eq!(
        cache_a.lookup_leaf(BStr::new(b"dir_a/ok.txt")).unwrap(),
        Some(TreeEntry {
            id: blob,
            mode: Mode::FILE,
        })
    );
    assert_eq!(
        cache_a.lookup_leaf(BStr::new(b"dir_b/ok.txt")).unwrap(),
        Some(TreeEntry {
            id: blob,
            mode: Mode::FILE,
        })
    );
    assert_eq!(cache_a.stats.tree_reads, 2);

    let err_a = cache_a
        .lookup_leaf(BStr::new(b"dir_a/bad_mode.txt"))
        .unwrap_err()
        .to_string();
    assert!(
        err_a.contains("dir_a/bad_mode.txt") && err_a.contains("0100644"),
        "unexpected diagnostic for dir_a/bad_mode.txt: {err_a}"
    );
    let err_b = cache_a
        .lookup_leaf(BStr::new(b"dir_b/bad_mode.txt"))
        .unwrap_err()
        .to_string();
    assert!(
        err_b.contains("dir_b/bad_mode.txt") && err_b.contains("0100644"),
        "unexpected diagnostic for dir_b/bad_mode.txt: {err_b}"
    );
    let err_gm = cache_a
        .lookup_leaf(BStr::new(b"dir_b/.gitmodules"))
        .unwrap_err()
        .to_string();
    assert!(
        err_gm.contains("dir_b/.gitmodules"),
        "unexpected diagnostic for dir_b/.gitmodules: {err_gm}"
    );
    let err_attr = cache_a
        .build_attr_index([BStr::new(b"dir_b/ok.txt")], false)
        .unwrap_err()
        .to_string();
    assert!(
        err_attr.contains("dir_b/.gitattributes") && err_attr.contains("0100644"),
        "unexpected diagnostic for dir_b/.gitattributes: {err_attr}"
    );
    assert_eq!(cache_a.stats.tree_reads, 2);

    // 2. Warming the OID cache through a valid logical directory must NOT bypass
    //    parent-entry mode or protected-component validation at another logical path.
    let valid_shared = write_raw_tree_bytes(&repo, &[(b"100644", b"ok.txt", blob)]);
    let root_b = write_raw_tree_bytes(
        &repo,
        &[
            (b"40000", b".git", valid_shared),
            (b"040755", b"bad_mode", valid_shared),
            (b"40000", b"good", valid_shared),
            (b"240000", b"noncanon_mode", valid_shared),
        ],
    );

    let mut cache_b = TreeLookupCache::new(&repo, root_b, protect);
    assert_eq!(
        cache_b.lookup_leaf(BStr::new(b"good/ok.txt")).unwrap(),
        Some(TreeEntry {
            id: blob,
            mode: Mode::FILE,
        })
    );
    assert_eq!(cache_b.stats.tree_reads, 2);

    let err_dir_mode = cache_b
        .lookup_leaf(BStr::new(b"bad_mode/ok.txt"))
        .unwrap_err()
        .to_string();
    assert!(
        err_dir_mode.contains("bad_mode") && err_dir_mode.contains("040755"),
        "unexpected diagnostic for bad_mode: {err_dir_mode}"
    );
    let err_noncanon = cache_b
        .lookup_leaf(BStr::new(b"noncanon_mode/ok.txt"))
        .unwrap_err()
        .to_string();
    assert!(
        err_noncanon.contains("noncanon_mode") && err_noncanon.contains("240000"),
        "unexpected diagnostic for noncanon_mode: {err_noncanon}"
    );
    let err_dotgit = cache_b
        .lookup_leaf(BStr::new(b".git/ok.txt"))
        .unwrap_err()
        .to_string();
    assert!(
        err_dotgit.contains(".git"),
        "unexpected diagnostic for .git: {err_dotgit}"
    );
    assert_eq!(cache_b.stats.tree_reads, 2);
}

#[test]
fn raw_validation_rejects_distinct_mode_tokens_with_same_decoded_fields() {
    use gix::objs::tree::EntryMode;

    let tmp = tempfile::TempDir::new().unwrap();
    let mut repo = gix::init(tmp.path().join("repo")).unwrap();
    repo.objects.enable_object_memory();

    let protect = test_protect_options();
    let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());
    let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"payload\n").unwrap();
    let child_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"inside.txt", blob)]);
    let empty_idx = gix::index::State::new(repo.object_hash());

    let decode_mode = |token: &[u8]| {
        let mut with_space = token.to_vec();
        with_space.push(b' ');
        EntryMode::from_bytes(&with_space).expect("gix decodes this serialized mode token")
    };

    // 1. Leaf mode pairs whose distinct serialized spellings collapse to the
    //    exact same decoded `gix::objs::tree::EntryMode` (and `normalized()`).
    for (lhs_mode, rhs_mode) in [
        (b"100644" as &[u8], b"0100644" as &[u8]),
        (b"100644", b"300644"),
        (b"100755", b"0100755"),
        (b"100755", b"300755"),
        (b"120000", b"0120000"),
        (b"120000", b"320000"),
        (b"160000", b"0160000"),
        (b"160000", b"360000"),
        (b"100664", b"0100664"),
        (b"000000", b"0"),
    ] {
        assert_eq!(
            decode_mode(lhs_mode),
            decode_mode(rhs_mode),
            "test pair {:?} vs {:?} must share decoded EntryMode",
            BStr::new(lhs_mode),
            BStr::new(rhs_mode)
        );
        let lhs_tree = write_raw_tree_bytes(&repo, &[(lhs_mode, b"f.txt", blob)]);
        let rhs_tree = write_raw_tree_bytes(&repo, &[(rhs_mode, b"f.txt", blob)]);

        // Mode-only change on identical OID in either direction must fail closed.
        assert!(
            diff_tree_entries(&repo, lhs_tree, rhs_tree, protect).is_err(),
            "diff {:?} -> {:?} on same OID must fail closed",
            BStr::new(lhs_mode),
            BStr::new(rhs_mode)
        );
        assert!(
            diff_tree_entries(&repo, rhs_tree, lhs_tree, protect).is_err(),
            "diff {:?} -> {:?} on same OID must fail closed",
            BStr::new(rhs_mode),
            BStr::new(lhs_mode)
        );
        // Addition from empty tree, baseline check, and on-demand lookup must fail closed.
        assert!(diff_tree_entries(&repo, empty_tree, rhs_tree, protect).is_err());
        assert!(matches!(
            check_staged_vs_baseline(&repo, rhs_tree, &empty_idx, None, protect),
            Err(SparseMergeError::Other(_))
        ));
        assert!(
            TreeLookupCache::new(&repo, rhs_tree, protect)
                .lookup_leaf(BStr::new(b"f.txt"))
                .is_err()
        );
    }

    // 2. Tree mode pairs with the same decoded EntryMode (including `40000` vs
    //    `240000` which decodes to canonical non-zero-padded `40000`, and
    //    `040000` vs `0040000` which both decode to zero-padded `040000`).
    for (lhs_mode, rhs_mode) in [
        (b"40000" as &[u8], b"240000" as &[u8]),
        (b"040000", b"0040000"),
    ] {
        assert_eq!(decode_mode(lhs_mode), decode_mode(rhs_mode));
        let lhs_tree = write_raw_tree_bytes(&repo, &[(lhs_mode, b"sub", child_tree)]);
        let rhs_tree = write_raw_tree_bytes(&repo, &[(rhs_mode, b"sub", child_tree)]);

        assert!(
            diff_tree_entries(&repo, lhs_tree, rhs_tree, protect).is_err(),
            "tree mode diff {:?} -> {:?} on same subtree OID must fail closed",
            BStr::new(lhs_mode),
            BStr::new(rhs_mode)
        );
        assert!(
            diff_tree_entries(&repo, rhs_tree, lhs_tree, protect).is_err(),
            "tree mode diff {:?} -> {:?} on same subtree OID must fail closed",
            BStr::new(rhs_mode),
            BStr::new(lhs_mode)
        );
        assert!(matches!(
            check_staged_vs_baseline(&repo, rhs_tree, &empty_idx, None, protect),
            Err(SparseMergeError::Other(_))
        ));
        assert!(
            TreeLookupCache::new(&repo, rhs_tree, protect)
                .lookup_leaf(BStr::new(b"sub/inside.txt"))
                .is_err()
        );
    }

    // 3. On-demand `.gitattributes` lookup rejects same-decoded-mode spellings.
    for bad_attr_mode in [b"0100644" as &[u8], b"300644"] {
        assert_eq!(decode_mode(b"100644"), decode_mode(bad_attr_mode));
        let bad_attr_tree = write_raw_tree_bytes(
            &repo,
            &[
                (bad_attr_mode, b".gitattributes", blob),
                (b"100644", b"f.txt", blob),
            ],
        );
        assert!(
            TreeLookupCache::new(&repo, bad_attr_tree, protect)
                .build_attr_index([BStr::new(b"f.txt")], false)
                .is_err()
        );
    }
}

#[test]
fn sparse_checkout_and_merge_reject_same_decoded_mode_spelling_without_mutating_state() {
    use crate::discovery::{OpenHooks, open_fail_closed};

    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let repo = gix::init(&repo_dir).unwrap();

    let blob_a = repo.write_blob(b"alpha\n").unwrap().detach();
    let blob_sub = repo.write_blob(b"sub\n").unwrap().detach();
    let sub_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"nested.txt", blob_sub)]);
    let base_tree = write_raw_tree_bytes(
        &repo,
        &[(b"100644", b"a.txt", blob_a), (b"40000", b"sub", sub_tree)],
    );
    let sig = gix::actor::Signature {
        name: "Tester".into(),
        email: "tester@example.invalid".into(),
        time: gix::date::Time::new(1_700_000_000, 0),
    };
    let head_commit = repo
        .commit_as(
            sig.to_ref(&mut Default::default()),
            sig.to_ref(&mut Default::default()),
            "HEAD",
            "base\n",
            base_tree,
            gix::commit::NO_PARENT_IDS,
        )
        .unwrap()
        .detach();

    fs::write(repo_dir.join("a.txt"), b"alpha\n").unwrap();
    fs::create_dir_all(repo_dir.join("sub")).unwrap();
    fs::write(repo_dir.join("sub/nested.txt"), b"sub\n").unwrap();
    let mut idx_state = gix::index::State::new(repo.object_hash());
    idx_state.dangerously_push_entry(
        Stat::default(),
        blob_a,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"a.txt"),
    );
    idx_state.dangerously_push_entry(
        Stat::default(),
        blob_sub,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"sub/nested.txt"),
    );
    idx_state.sort_entries();
    let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
    idx_file
        .write(Default::default(), Default::default())
        .unwrap();
    let index_bytes_before = fs::read(repo.index_path()).unwrap();

    let env = test_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    let bad_trees = [
        // Mode-only change `100644` -> `0100644` on identical OID.
        write_raw_tree_bytes(
            &opened.repo,
            &[(b"0100644", b"a.txt", blob_a), (b"40000", b"sub", sub_tree)],
        ),
        // Mode-only change `100644` -> `300644` on identical OID.
        write_raw_tree_bytes(
            &opened.repo,
            &[(b"300644", b"a.txt", blob_a), (b"40000", b"sub", sub_tree)],
        ),
        // Mode-only change `40000` -> `240000` on identical subtree OID.
        write_raw_tree_bytes(
            &opened.repo,
            &[(b"100644", b"a.txt", blob_a), (b"240000", b"sub", sub_tree)],
        ),
    ];

    for bad_tree in bad_trees {
        assert!(sparse_checkout_trees(&opened, base_tree, bad_tree).is_err());

        let bad_commit = opened
            .repo
            .write_object(&gix::objs::Commit {
                tree: bad_tree,
                parents: [head_commit].into(),
                author: sig.clone(),
                committer: sig.clone(),
                encoding: None,
                message: "bad mode spelling\n".into(),
                extra_headers: Vec::new(),
            })
            .unwrap()
            .detach();
        assert!(merge_clean_into_index(&opened, bad_commit).is_err());

        // Index, checkout, HEAD, and merge state must remain completely untouched.
        assert_eq!(
            fs::read(opened.repo.index_path()).unwrap(),
            index_bytes_before
        );
        assert_eq!(
            fs::read_to_string(repo_dir.join("a.txt")).unwrap(),
            "alpha\n"
        );
        assert_eq!(
            fs::read_to_string(repo_dir.join("sub/nested.txt")).unwrap(),
            "sub\n"
        );
        assert_eq!(opened.repo.head_commit().unwrap().id, head_commit);
        assert!(!opened.git_dir.join("MERGE_HEAD").exists());
    }
}

#[test]
fn validate_three_way_merge_inputs_skips_identical_subtrees_and_rejects_changed_entries() {
    let tmp = tempfile::TempDir::new().unwrap();
    let mut repo = gix::init(tmp.path().join("repo")).unwrap();
    repo.objects.enable_object_memory();

    let protect = test_protect_options();
    let blob_v1 = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"v1\n").unwrap();
    let blob_ours = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"ours\n").unwrap();
    let blob_theirs = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"theirs\n").unwrap();
    // Deliberately non-existent subtree OID shared identically across all three inputs.
    let missing_subtree_oid = gix::ObjectId::Sha1([0xbc; 20]);

    let base = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a.txt", blob_v1),
            (b"40000", b"untouched", missing_subtree_oid),
        ],
    );
    let ours_clean = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a.txt", blob_ours),
            (b"40000", b"untouched", missing_subtree_oid),
        ],
    );
    let theirs_clean = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a.txt", blob_v1),
            (b"100644", b"b.txt", blob_theirs),
            (b"40000", b"untouched", missing_subtree_oid),
        ],
    );
    let theirs_bad = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a.txt", blob_v1),
            (b"0100644", b"b.txt", blob_theirs),
            (b"40000", b"untouched", missing_subtree_oid),
        ],
    );

    // Clean divergent inputs skip `missing_subtree_oid` without reading it.
    validate_three_way_merge_inputs(
        &repo,
        MergeTreeIds {
            base,
            ours: ours_clean,
            theirs: theirs_clean,
        },
        protect,
    )
    .unwrap();

    // Malformed changed entry in `theirs` fails closed while still skipping `untouched`.
    assert!(
        validate_three_way_merge_inputs(
            &repo,
            MergeTreeIds {
                base,
                ours: ours_clean,
                theirs: theirs_bad,
            },
            protect,
        )
        .is_err()
    );
}

#[test]
fn divergent_three_way_merge_rejects_inputs_before_gix_normalization_without_mutating_state() {
    use crate::discovery::{OpenHooks, open_fail_closed};

    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let repo = gix::init(&repo_dir).unwrap();

    let base_lines = repo.write_blob(b"1\n2\n3\n4\n5\n6\n7\n").unwrap().detach();
    let our_lines = repo
        .write_blob(b"ours\n1\n2\n3\n4\n5\n6\n7\n")
        .unwrap()
        .detach();
    let their_lines = repo
        .write_blob(b"1\n2\n3\n4\n5\n6\n7\ntheirs\n")
        .unwrap()
        .detach();
    let blob_extra = repo.write_blob(b"extra\n").unwrap().detach();
    let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());
    let expected_merged_blob = gix::objs::compute_hash(
        repo.object_hash(),
        gix::objs::Kind::Blob,
        b"ours\n1\n2\n3\n4\n5\n6\n7\ntheirs\n",
    )
    .unwrap();

    let sig = gix::actor::Signature {
        name: "Tester".into(),
        email: "tester@example.invalid".into(),
        time: gix::date::Time::new(1_700_000_000, 0),
    };
    let sub_v1 = write_raw_tree_bytes(&repo, &[(b"100644", b"x.txt", base_lines)]);
    let sub_v2 = write_raw_tree_bytes(&repo, &[(b"100644", b"x.txt", blob_extra)]);
    let base_tree = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a.txt", base_lines),
            (b"40000", b"sub", sub_v1),
        ],
    );
    let base_commit = repo
        .commit_as(
            sig.to_ref(&mut Default::default()),
            sig.to_ref(&mut Default::default()),
            "HEAD",
            "base\n",
            base_tree,
            gix::commit::NO_PARENT_IDS,
        )
        .unwrap()
        .detach();
    let our_tree = write_raw_tree_bytes(
        &repo,
        &[(b"100644", b"a.txt", our_lines), (b"40000", b"sub", sub_v1)],
    );
    let head_commit = repo
        .commit_as(
            sig.to_ref(&mut Default::default()),
            sig.to_ref(&mut Default::default()),
            "HEAD",
            "ours\n",
            our_tree,
            [base_commit],
        )
        .unwrap()
        .detach();

    fs::write(repo_dir.join("a.txt"), b"ours\n1\n2\n3\n4\n5\n6\n7\n").unwrap();
    fs::create_dir_all(repo_dir.join("sub")).unwrap();
    fs::write(repo_dir.join("sub/x.txt"), b"1\n2\n3\n4\n5\n6\n7\n").unwrap();
    let mut idx_state = gix::index::State::new(repo.object_hash());
    idx_state.dangerously_push_entry(
        Stat::default(),
        our_lines,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"a.txt"),
    );
    idx_state.dangerously_push_entry(
        Stat::default(),
        base_lines,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"sub/x.txt"),
    );
    idx_state.sort_entries();
    let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
    idx_file
        .write(Default::default(), Default::default())
        .unwrap();
    let index_bytes_before = fs::read(repo.index_path()).unwrap();

    let env = test_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // Each divergent `theirs` tree would be normalized into a clean canonical
    // merged tree by `gix_merge::tree` if input validation ran only on the result.
    let malformed_divergent_theirs = [
        // Noncanonical blob mode normalized to `100644` by `gix_merge::tree`.
        write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"100644", b"a.txt", their_lines),
                (b"100664", b"b.txt", blob_extra),
                (b"40000", b"sub", sub_v1),
            ],
        ),
        // Same-decoded-mode spelling `0100644` on the 3-way merged file itself.
        write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"0100644", b"a.txt", their_lines),
                (b"40000", b"sub", sub_v1),
            ],
        ),
        // Raw filename with '/' that `gix_merge::tree` splits during `editor.upsert`.
        write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"100644", b"a.txt", their_lines),
                (b"100644", b"foo/bar", blob_extra),
                (b"40000", b"sub", sub_v1),
            ],
        ),
        // Empty `.git` directory dropped during merge tree normalization.
        write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"40000", b".git", empty_tree),
                (b"100644", b"a.txt", their_lines),
                (b"40000", b"sub", sub_v1),
            ],
        ),
        // Noncanonical tree mode (`040000` and `240000`) normalized to `40000`.
        write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"100644", b"a.txt", their_lines),
                (b"040000", b"sub", sub_v2),
            ],
        ),
        write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"100644", b"a.txt", their_lines),
                (b"240000", b"sub", sub_v2),
            ],
        ),
    ];

    for bad_theirs in malformed_divergent_theirs {
        let their_commit = opened
            .repo
            .write_object(&gix::objs::Commit {
                tree: bad_theirs,
                parents: [base_commit].into(),
                author: sig.clone(),
                committer: sig.clone(),
                encoding: None,
                message: "divergent malformed theirs\n".into(),
                extra_headers: Vec::new(),
            })
            .unwrap()
            .detach();

        assert!(merge_clean_into_index(&opened, their_commit).is_err());
        assert!(
            opened
                .repo
                .try_find_object(expected_merged_blob)
                .unwrap()
                .is_none(),
            "merged blob must not be persisted when divergent input validation fails"
        );
        assert!(!opened.git_dir.join("MERGE_HEAD").exists());
        assert_eq!(
            fs::read(opened.repo.index_path()).unwrap(),
            index_bytes_before
        );
        assert_eq!(
            fs::read_to_string(repo_dir.join("a.txt")).unwrap(),
            "ours\n1\n2\n3\n4\n5\n6\n7\n"
        );
        assert_eq!(
            fs::read_to_string(repo_dir.join("sub/x.txt")).unwrap(),
            "1\n2\n3\n4\n5\n6\n7\n"
        );
        assert!(!repo_dir.join("b.txt").exists());
        assert!(!repo_dir.join("foo").exists());
        assert_eq!(opened.repo.head_commit().unwrap().id, head_commit);
    }
}

#[test]
fn divergent_three_way_merge_rejects_malformed_base_entry_normalized_by_ours() {
    use crate::discovery::{OpenHooks, open_fail_closed};

    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let repo = gix::init(&repo_dir).unwrap();

    let blob_a_v1 = repo.write_blob(b"a1\n").unwrap().detach();
    let blob_a_v2 = repo.write_blob(b"a2\n").unwrap().detach();
    let blob_b = repo.write_blob(b"b\n").unwrap().detach();
    let sig = gix::actor::Signature {
        name: "Tester".into(),
        email: "tester@example.invalid".into(),
        time: gix::date::Time::new(1_700_000_000, 0),
    };

    // Base has noncanonical mode `100664` on `b.txt`; `ours` normalized it to
    // `100644`, while `theirs` modified `a.txt` and kept `b.txt` unchanged.
    let base_tree = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a.txt", blob_a_v1),
            (b"100664", b"b.txt", blob_b),
        ],
    );
    let base_commit = repo
        .commit_as(
            sig.to_ref(&mut Default::default()),
            sig.to_ref(&mut Default::default()),
            "HEAD",
            "base\n",
            base_tree,
            gix::commit::NO_PARENT_IDS,
        )
        .unwrap()
        .detach();
    let our_tree = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a.txt", blob_a_v1),
            (b"100644", b"b.txt", blob_b),
        ],
    );
    let head_commit = repo
        .commit_as(
            sig.to_ref(&mut Default::default()),
            sig.to_ref(&mut Default::default()),
            "HEAD",
            "ours\n",
            our_tree,
            [base_commit],
        )
        .unwrap()
        .detach();
    let their_tree = write_raw_tree_bytes(
        &repo,
        &[
            (b"100644", b"a.txt", blob_a_v2),
            (b"100664", b"b.txt", blob_b),
        ],
    );
    let their_commit = repo
        .write_object(&gix::objs::Commit {
            tree: their_tree,
            parents: [base_commit].into(),
            author: sig.clone(),
            committer: sig.clone(),
            encoding: None,
            message: "theirs\n".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();

    fs::write(repo_dir.join("a.txt"), b"a1\n").unwrap();
    fs::write(repo_dir.join("b.txt"), b"b\n").unwrap();
    let mut idx_state = gix::index::State::new(repo.object_hash());
    idx_state.dangerously_push_entry(
        Stat::default(),
        blob_a_v1,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"a.txt"),
    );
    idx_state.dangerously_push_entry(
        Stat::default(),
        blob_b,
        Flags::empty(),
        Mode::FILE,
        BStr::new(b"b.txt"),
    );
    idx_state.sort_entries();
    let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
    idx_file
        .write(Default::default(), Default::default())
        .unwrap();
    let index_bytes_before = fs::read(repo.index_path()).unwrap();

    let env = test_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    assert!(merge_clean_into_index(&opened, their_commit).is_err());
    assert!(!opened.git_dir.join("MERGE_HEAD").exists());
    assert_eq!(
        fs::read(opened.repo.index_path()).unwrap(),
        index_bytes_before
    );
    assert_eq!(fs::read_to_string(repo_dir.join("a.txt")).unwrap(), "a1\n");
    assert_eq!(fs::read_to_string(repo_dir.join("b.txt")).unwrap(), "b\n");
    assert_eq!(opened.repo.head_commit().unwrap().id, head_commit);
}
