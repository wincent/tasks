use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use crate::common::make_fifo;
use crate::fixtures::{
    build_criss_cross_history, clean_env, clean_env_minimal, commit_files, commit_tree_plumbing,
    init_git_repo, init_tasks_repo_with, invoke_cli, open_default, run_git, snapshot_tree,
};
use gix::bstr::ByteSlice;
use gix::index::entry::Flags;
use gix::objs::tree::{Entry as TreeEntryObj, EntryKind};
use gix::prelude::Write as ObjWrite;
use tasks::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use tasks::safe_fs::MAX_CONFIG_BYTES;
use tasks::sparse_merge::{SparseMergeError, merge_clean_into_index, sparse_checkout_trees};
use tasks::transactions::merge_would_keep_tree;
use tasks::worktrees::{
    ActorSignature, add_attached_worktree, add_detached_worktree_with_committer,
};
use tempfile::TempDir;

#[test]
fn sparse_merge_preflight_refuses_symlinked_parents_before_reading_and_handles_symlink_to_dir() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::create_dir_all(repo_dir.join("sub")).unwrap();
    fs::write(repo_dir.join("sub/file.txt"), "base\n").unwrap();
    fs::create_dir_all(repo_dir.join("nested/deep")).unwrap();
    fs::write(repo_dir.join("nested/deep/gone.txt"), "remove me\n").unwrap();
    fs::write(repo_dir.join("nested/keep.txt"), "keep me\n").unwrap();
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    // Branch that modifies sub/file.txt, adds escape/pwned.txt, and removes nested/deep/gone.txt.
    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::write(repo_dir.join("sub/file.txt"), "theirs\n").unwrap();
    fs::create_dir_all(repo_dir.join("escape")).unwrap();
    fs::write(repo_dir.join("escape/pwned.txt"), "pwned\n").unwrap();
    fs::remove_file(repo_dir.join("nested/deep/gone.txt")).unwrap();
    run_git(&repo_dir, &["add", "-A"]);
    run_git(&repo_dir, &["commit", "-m", "theirs"]);
    let theirs_id =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    run_git(&repo_dir, &["checkout", "main"]);
    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let base_tree = opened
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let theirs_tree = opened
        .repo
        .find_commit(theirs_id)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // 1. Replace tracked `sub` directory with a symlink pointing to an external
    //    directory containing a dirty file (and also a FIFO / unreadable file).
    //    Preflight MUST reject the symlinked parent BEFORE reading `sub/file.txt`.
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file.txt"), "outside-secret-dirty\n").unwrap();
    fs::remove_dir_all(repo_dir.join("sub")).unwrap();
    symlink(&outside, repo_dir.join("sub")).unwrap();

    let checkout_err = sparse_checkout_trees(&opened, base_tree, theirs_tree).unwrap_err();
    assert!(
        checkout_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal before reading sub/file.txt, got: {checkout_err}"
    );
    let merge_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        merge_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal in merge before reading sub/file.txt, got: {merge_err}"
    );
    assert!(!opened.git_dir.join("MERGE_HEAD").exists());

    // Even if the external target at sub/file.txt is a FIFO (which would block
    // or report changed file type if traversed), preflight refuses the symlinked
    // parent immediately without touching it.
    fs::remove_file(outside.join("file.txt")).unwrap();
    make_fifo(&outside.join("file.txt"));
    let fifo_err = sparse_checkout_trees(&opened, base_tree, theirs_tree).unwrap_err();
    assert!(
        fifo_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal for FIFO behind symlinked parent, got: {fifo_err}"
    );
    fs::remove_file(outside.join("file.txt")).unwrap();

    // Restore real `sub/file.txt`.
    fs::remove_file(repo_dir.join("sub")).unwrap();
    fs::create_dir(repo_dir.join("sub")).unwrap();
    fs::write(repo_dir.join("sub/file.txt"), "base\n").unwrap();

    // 2. Untracked symlink `escape` pointing to an outside directory MUST fail
    //    with "symlinked parent" without creating `outside/pwned.txt` or writing
    //    `MERGE_HEAD` — both when `outside/pwned.txt` is absent and when it
    //    already exists (so preflight never probes the outside directory and
    //    reports an untracked file collision).
    symlink(&outside, repo_dir.join("escape")).unwrap();
    let absent_checkout_err = sparse_checkout_trees(&opened, base_tree, theirs_tree).unwrap_err();
    assert!(
        absent_checkout_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal without creating outside/pwned.txt, got: {absent_checkout_err}"
    );
    assert!(!outside.join("pwned.txt").exists());
    let absent_merge_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        absent_merge_err.to_string().contains("symlinked parent"),
        "expected merge symlinked parent refusal without creating outside/pwned.txt, got: {absent_merge_err}"
    );
    assert!(!outside.join("pwned.txt").exists());
    assert!(!opened.git_dir.join("MERGE_HEAD").exists());

    fs::write(outside.join("pwned.txt"), "outside-existing\n").unwrap();
    let escape_checkout_err = sparse_checkout_trees(&opened, base_tree, theirs_tree).unwrap_err();
    assert!(
        escape_checkout_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal without probing outside/pwned.txt, got: {escape_checkout_err}"
    );
    let escape_merge_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        escape_merge_err.to_string().contains("symlinked parent"),
        "expected merge symlinked parent refusal without probing outside/pwned.txt, got: {escape_merge_err}"
    );
    assert!(!opened.git_dir.join("MERGE_HEAD").exists());
    assert_eq!(
        fs::read_to_string(outside.join("pwned.txt")).unwrap(),
        "outside-existing\n"
    );
    fs::remove_file(repo_dir.join("escape")).unwrap();

    // 3. Clean checkout succeeds and prunes empty parent dir `nested/deep` while
    //    preserving non-empty ancestor `nested`.
    sparse_checkout_trees(&opened, base_tree, theirs_tree).unwrap();
    assert!(!repo_dir.join("nested/deep").exists());
    assert!(repo_dir.join("nested/keep.txt").is_file());
    assert_eq!(
        fs::read_to_string(repo_dir.join("escape/pwned.txt")).unwrap(),
        "pwned\n"
    );

    // 4. Legitimate tracked symlink-to-directory transition (`linkdir` -> `linkdir/new.txt`)
    //    MUST NOT traverse the symlink into `outside` (even if `outside/new.txt` exists)
    //    and MUST replace `linkdir` cleanly inside the worktree.
    let sym_repo = tmp.path().join("sym-to-dir");
    fs::create_dir(&sym_repo).unwrap();
    run_git(&sym_repo, &["init", "-b", "main"]);
    fs::write(outside.join("new.txt"), "outside-untouched\n").unwrap();
    symlink(&outside, sym_repo.join("linkdir")).unwrap();
    run_git(&sym_repo, &["add", "linkdir"]);
    run_git(&sym_repo, &["commit", "-m", "tracked symlink"]);
    let sym_base_tree = open_fail_closed(&sym_repo, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&sym_repo, &["checkout", "-b", "replace-with-dir"]);
    fs::remove_file(sym_repo.join("linkdir")).unwrap();
    fs::create_dir(sym_repo.join("linkdir")).unwrap();
    fs::write(sym_repo.join("linkdir/new.txt"), "inside-worktree\n").unwrap();
    run_git(&sym_repo, &["add", "-A"]);
    run_git(&sym_repo, &["commit", "-m", "replace symlink with dir"]);
    let sym_target_tree = open_fail_closed(&sym_repo, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&sym_repo, &["checkout", "main"]);
    let sym_opened = open_fail_closed(&sym_repo, &env, &OpenHooks::default()).unwrap();
    sparse_checkout_trees(&sym_opened, sym_base_tree, sym_target_tree).unwrap();
    assert!(
        fs::symlink_metadata(sym_repo.join("linkdir"))
            .unwrap()
            .file_type()
            .is_dir()
    );
    assert_eq!(
        fs::read_to_string(sym_repo.join("linkdir/new.txt")).unwrap(),
        "inside-worktree\n"
    );
    assert_eq!(
        fs::read_to_string(outside.join("new.txt")).unwrap(),
        "outside-untouched\n"
    );
}

#[test]
fn merge_clean_into_index_refuses_symlink_fifo_and_dir_merge_head() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("shared.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    run_git(&repo_dir, &["add", "shared.txt"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::write(
        repo_dir.join("shared.txt"),
        "one\ntwo\nthree\nfour\ntheirs\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "shared.txt"]);
    run_git(&repo_dir, &["commit", "-m", "theirs"]);
    let theirs_id =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(
        repo_dir.join("shared.txt"),
        "ours\ntwo\nthree\nfour\nfive\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "shared.txt"]);
    run_git(&repo_dir, &["commit", "-m", "ours"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let merged_blob_id = gix::objs::compute_hash(
        opened.repo.object_hash(),
        gix::objs::Kind::Blob,
        b"ours\ntwo\nthree\nfour\ntheirs\n",
    )
    .unwrap();
    let idx_before = fs::read(opened.git_dir.join("index")).unwrap();
    let merge_head_path = opened.git_dir.join("MERGE_HEAD");

    // 1. Symlink pointing to an existing external file must be refused without
    //    modifying the target, index, worktree, or live ODB.
    let outside_target = tmp.path().join("outside-target.txt");
    fs::write(&outside_target, "do-not-overwrite\n").unwrap();
    symlink(&outside_target, &merge_head_path).unwrap();
    let sym_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        sym_err.to_string().contains("MERGE_HEAD")
            && sym_err.to_string().contains("not a regular file"),
        "expected MERGE_HEAD regular-file refusal, got: {sym_err}"
    );
    assert_eq!(
        fs::read_to_string(&outside_target).unwrap(),
        "do-not-overwrite\n"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("shared.txt")).unwrap(),
        "ours\ntwo\nthree\nfour\nfive\n"
    );
    assert_eq!(idx_before, fs::read(opened.git_dir.join("index")).unwrap());
    assert!(
        opened
            .repo
            .try_find_object(merged_blob_id)
            .unwrap()
            .is_none(),
        "merged blob must not leak into real ODB on MERGE_HEAD refusal"
    );
    fs::remove_file(&merge_head_path).unwrap();

    // 2. Dangling symlink must be refused without creating its target.
    let outside_absent = tmp.path().join("outside-absent.txt");
    symlink(&outside_absent, &merge_head_path).unwrap();
    let dangling_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        dangling_err.to_string().contains("not a regular file"),
        "expected dangling MERGE_HEAD refusal, got: {dangling_err}"
    );
    assert!(fs::symlink_metadata(&outside_absent).is_err());
    fs::remove_file(&merge_head_path).unwrap();

    // 3. Pre-existing FIFO must be refused immediately without blocking.
    make_fifo(&merge_head_path);
    let fifo_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        fifo_err.to_string().contains("not a regular file"),
        "expected FIFO MERGE_HEAD refusal, got: {fifo_err}"
    );
    fs::remove_file(&merge_head_path).unwrap();

    // 4. Pre-existing directory must be refused.
    fs::create_dir(&merge_head_path).unwrap();
    let dir_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        dir_err.to_string().contains("not a regular file"),
        "expected directory MERGE_HEAD refusal, got: {dir_err}"
    );
    fs::remove_dir(&merge_head_path).unwrap();

    // 5. Once cleared, clean merge writes MERGE_HEAD as a regular file and updates worktree.
    merge_clean_into_index(&opened, theirs_id).unwrap();
    assert!(
        fs::symlink_metadata(&merge_head_path)
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(&merge_head_path).unwrap(),
        format!("{theirs_id}\n")
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("shared.txt")).unwrap(),
        "ours\ntwo\nthree\nfour\ntheirs\n"
    );
}

struct FileDirTransitionFixture {
    repo_dir: PathBuf,
    outside: PathBuf,
    env: DiscoveryEnv,
    base_tree: gix::ObjectId,
    ours_tree: gix::ObjectId,
    theirs_tree: gix::ObjectId,
    theirs_id: gix::ObjectId,
}

fn init_file_dir_transition_fixture(tmp: &TempDir) -> FileDirTransitionFixture {
    let env = clean_env(tmp.path());
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.txt"), "outside-untouched\n").unwrap();

    let repo_dir = tmp.path().join("transitions");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("shared.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    fs::write(repo_dir.join("f2d"), "was-a-file\n").unwrap();
    fs::create_dir_all(repo_dir.join("nested")).unwrap();
    fs::write(repo_dir.join("nested/item"), "nested-file\n").unwrap();
    fs::create_dir_all(repo_dir.join("d2f/sub")).unwrap();
    fs::write(repo_dir.join("d2f/bar"), "dir-bar\n").unwrap();
    fs::write(repo_dir.join("d2f/sub/baz"), "dir-baz\n").unwrap();
    symlink(&outside, repo_dir.join("d2f/link")).unwrap();
    run_git(&repo_dir, &["add", "-A"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    let base_tree = open_fail_closed(&repo_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Create `theirs` branch replacing file->dir and dir->file while also
    // making a non-conflicting edit to `shared.txt`.
    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::write(
        repo_dir.join("shared.txt"),
        "one\ntwo\nthree\nfour\ntheirs\n",
    )
    .unwrap();
    fs::remove_file(repo_dir.join("f2d")).unwrap();
    fs::create_dir_all(repo_dir.join("f2d/sub")).unwrap();
    fs::write(repo_dir.join("f2d/bar"), "now-in-dir\n").unwrap();
    fs::write(repo_dir.join("f2d/sub/leaf"), "deep-leaf\n").unwrap();

    fs::remove_file(repo_dir.join("nested/item")).unwrap();
    fs::create_dir_all(repo_dir.join("nested/item/deep")).unwrap();
    fs::write(repo_dir.join("nested/item/deep/leaf.txt"), "nested-dir\n").unwrap();

    fs::remove_dir_all(repo_dir.join("d2f")).unwrap();
    fs::write(repo_dir.join("d2f"), "now-a-file\n").unwrap();
    run_git(&repo_dir, &["add", "-A"]);
    run_git(&repo_dir, &["commit", "-m", "theirs transitions"]);
    let theirs_id =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    let theirs_tree = open_fail_closed(&repo_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Advance `main` with a non-conflicting edit to `shared.txt`.
    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(
        repo_dir.join("shared.txt"),
        "ours\ntwo\nthree\nfour\nfive\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "shared.txt"]);
    run_git(&repo_dir, &["commit", "-m", "ours"]);
    let ours_tree = open_fail_closed(&repo_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    FileDirTransitionFixture {
        repo_dir,
        outside,
        env,
        base_tree,
        ours_tree,
        theirs_tree,
        theirs_id,
    }
}

#[test]
fn sparse_checkout_supports_roundtrip_file_and_directory_transitions() {
    let tmp = TempDir::new().unwrap();
    let fx = init_file_dir_transition_fixture(&tmp);

    // Forward (file->dir & dir->file, with an empty subdirectory inside `d2f`).
    fs::create_dir_all(fx.repo_dir.join("d2f/empty_sub/deep_empty")).unwrap();
    let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
    sparse_checkout_trees(&opened, fx.ours_tree, fx.theirs_tree).unwrap();
    assert!(fx.repo_dir.join("f2d").is_dir());
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("f2d/bar")).unwrap(),
        "now-in-dir\n"
    );
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("f2d/sub/leaf")).unwrap(),
        "deep-leaf\n"
    );
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("nested/item/deep/leaf.txt")).unwrap(),
        "nested-dir\n"
    );
    assert!(
        fs::symlink_metadata(fx.repo_dir.join("d2f"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("d2f")).unwrap(),
        "now-a-file\n"
    );
    assert_eq!(
        fs::read_to_string(fx.outside.join("keep.txt")).unwrap(),
        "outside-untouched\n"
    );

    // Reverse checkout back to `ours_tree` (exercises both directions again).
    sparse_checkout_trees(&opened, fx.theirs_tree, fx.ours_tree).unwrap();
    assert!(
        fs::symlink_metadata(fx.repo_dir.join("f2d"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("f2d")).unwrap(),
        "was-a-file\n"
    );
    assert!(
        fs::symlink_metadata(fx.repo_dir.join("nested/item"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert!(fx.repo_dir.join("d2f").is_dir());
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("d2f/bar")).unwrap(),
        "dir-bar\n"
    );
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("d2f/sub/baz")).unwrap(),
        "dir-baz\n"
    );
    assert!(
        fs::symlink_metadata(fx.repo_dir.join("d2f/link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(run_git(&fx.repo_dir, &["status", "--porcelain"]).trim(), "");
}

#[test]
fn merge_clean_into_index_supports_file_and_directory_transitions() {
    let tmp = TempDir::new().unwrap();
    let fx = init_file_dir_transition_fixture(&tmp);

    let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
    merge_clean_into_index(&opened, fx.theirs_id).unwrap();
    assert!(fx.repo_dir.join("f2d").is_dir());
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("f2d/bar")).unwrap(),
        "now-in-dir\n"
    );
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("f2d/sub/leaf")).unwrap(),
        "deep-leaf\n"
    );
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("nested/item/deep/leaf.txt")).unwrap(),
        "nested-dir\n"
    );
    assert!(
        fs::symlink_metadata(fx.repo_dir.join("d2f"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("d2f")).unwrap(),
        "now-a-file\n"
    );
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("shared.txt")).unwrap(),
        "ours\ntwo\nthree\nfour\ntheirs\n"
    );
    assert_eq!(
        fs::read_to_string(fx.outside.join("keep.txt")).unwrap(),
        "outside-untouched\n"
    );
    // Worktree matches merged index cleanly (only staged diffs against HEAD).
    assert_eq!(run_git(&fx.repo_dir, &["diff"]).trim(), "");
    assert!(fx.base_tree != fx.theirs_tree);
}

#[test]
fn sparse_checkout_supports_omitted_file_and_directory_transitions() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env(tmp.path());

    // Sparse-checkout enabled: file->dir where target is omitted and dir->file
    // where target is omitted.
    let sparse_dir = tmp.path().join("sparse-transitions");
    fs::create_dir(&sparse_dir).unwrap();
    run_git(&sparse_dir, &["init", "-b", "main"]);
    fs::write(sparse_dir.join("keep.txt"), "keep\n").unwrap();
    fs::write(sparse_dir.join("f2d"), "file\n").unwrap();
    fs::create_dir_all(sparse_dir.join("d2f")).unwrap();
    fs::write(sparse_dir.join("d2f/bar"), "bar\n").unwrap();
    run_git(&sparse_dir, &["add", "-A"]);
    run_git(&sparse_dir, &["commit", "-m", "base"]);
    let sparse_base_tree = open_fail_closed(&sparse_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&sparse_dir, &["checkout", "-b", "next"]);
    fs::remove_file(sparse_dir.join("f2d")).unwrap();
    fs::create_dir_all(sparse_dir.join("f2d")).unwrap();
    fs::write(sparse_dir.join("f2d/bar"), "new-bar\n").unwrap();
    fs::remove_dir_all(sparse_dir.join("d2f")).unwrap();
    fs::write(sparse_dir.join("d2f"), "new-file\n").unwrap();
    run_git(&sparse_dir, &["add", "-A"]);
    run_git(&sparse_dir, &["commit", "-m", "next"]);
    let sparse_next_tree = open_fail_closed(&sparse_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&sparse_dir, &["checkout", "main"]);
    run_git(&sparse_dir, &["config", "core.sparseCheckout", "true"]);
    fs::create_dir_all(sparse_dir.join(".git/info")).unwrap();
    fs::write(
        sparse_dir.join(".git/info/sparse-checkout"),
        "/keep.txt\n!/f2d/\n!/d2f\n",
    )
    .unwrap();
    let sparse_opened = open_fail_closed(&sparse_dir, &env, &OpenHooks::default()).unwrap();
    sparse_checkout_trees(&sparse_opened, sparse_base_tree, sparse_next_tree).unwrap();
    assert!(!sparse_dir.join("f2d").exists());
    assert!(!sparse_dir.join("d2f").exists());
    assert_eq!(
        fs::read_to_string(sparse_dir.join("keep.txt")).unwrap(),
        "keep\n"
    );
}

#[test]
fn sparse_checkout_and_merge_reject_dirty_file_directory_transitions() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env(tmp.path());
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "outside-secret\n").unwrap();

    // --- A. Directory-to-file negative cases ---
    let d2f_repo = tmp.path().join("d2f-dirty");
    fs::create_dir(&d2f_repo).unwrap();
    run_git(&d2f_repo, &["init", "-b", "main"]);
    fs::write(d2f_repo.join(".gitignore"), "*.ignored\n").unwrap();
    fs::create_dir_all(d2f_repo.join("foo/sub")).unwrap();
    fs::write(d2f_repo.join("foo/bar"), "tracked-bar\n").unwrap();
    fs::write(d2f_repo.join("foo/sub/baz"), "tracked-baz\n").unwrap();
    run_git(&d2f_repo, &["add", "-A"]);
    run_git(&d2f_repo, &["commit", "-m", "base dir"]);

    run_git(&d2f_repo, &["checkout", "-b", "to-file"]);
    fs::remove_dir_all(d2f_repo.join("foo")).unwrap();
    fs::write(d2f_repo.join("foo"), "replacement-file\n").unwrap();
    run_git(&d2f_repo, &["add", "-A"]);
    run_git(&d2f_repo, &["commit", "-m", "replace dir with file"]);
    let to_file_id =
        gix::ObjectId::from_hex(run_git(&d2f_repo, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    let to_file_tree = open_fail_closed(&d2f_repo, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&d2f_repo, &["checkout", "main"]);
    fs::write(d2f_repo.join("unrelated.txt"), "ours\n").unwrap();
    run_git(&d2f_repo, &["add", "unrelated.txt"]);
    run_git(&d2f_repo, &["commit", "-m", "ours"]);
    let d2f_opened = open_fail_closed(&d2f_repo, &env, &OpenHooks::default()).unwrap();
    let d2f_ours_tree = d2f_opened
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let idx_before = fs::read(d2f_opened.git_dir.join("index")).unwrap();

    // 1. Untracked file inside replaced directory -> DirtyWorktree.
    fs::write(d2f_repo.join("foo/sub/untracked.txt"), "keep-me\n").unwrap();
    let err = sparse_checkout_trees(&d2f_opened, d2f_ours_tree, to_file_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for untracked file inside replaced dir, got: {err:?}"
    );
    let merge_err = merge_clean_into_index(&d2f_opened, to_file_id).unwrap_err();
    assert!(
        matches!(merge_err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree in merge for untracked file inside replaced dir, got: {merge_err:?}"
    );
    assert!(!d2f_opened.git_dir.join("MERGE_HEAD").exists());
    assert_eq!(
        idx_before,
        fs::read(d2f_opened.git_dir.join("index")).unwrap()
    );
    assert_eq!(
        fs::read_to_string(d2f_repo.join("foo/sub/untracked.txt")).unwrap(),
        "keep-me\n"
    );
    assert_eq!(
        fs::read_to_string(d2f_repo.join("foo/bar")).unwrap(),
        "tracked-bar\n"
    );
    fs::remove_file(d2f_repo.join("foo/sub/untracked.txt")).unwrap();

    // 2. Ignored file inside replaced directory -> DirtyWorktree.
    fs::write(d2f_repo.join("foo/build.ignored"), "ignored-data\n").unwrap();
    let err = sparse_checkout_trees(&d2f_opened, d2f_ours_tree, to_file_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for ignored file inside replaced dir, got: {err:?}"
    );
    let merge_err = merge_clean_into_index(&d2f_opened, to_file_id).unwrap_err();
    assert!(
        matches!(merge_err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree in merge for ignored file inside replaced dir, got: {merge_err:?}"
    );
    fs::remove_file(d2f_repo.join("foo/build.ignored")).unwrap();

    // 3. Untracked symlink inside replaced directory -> DirtyWorktree without
    //    traversing or modifying outside directory.
    symlink(&outside, d2f_repo.join("foo/untracked_link")).unwrap();
    let err = sparse_checkout_trees(&d2f_opened, d2f_ours_tree, to_file_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for untracked symlink inside replaced dir, got: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "outside-secret\n"
    );
    fs::remove_file(d2f_repo.join("foo/untracked_link")).unwrap();

    // 4. Dirty tracked file inside replaced directory -> DirtyWorktree.
    fs::write(d2f_repo.join("foo/bar"), "modified-bar\n").unwrap();
    let err = sparse_checkout_trees(&d2f_opened, d2f_ours_tree, to_file_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for dirty tracked file inside replaced dir, got: {err:?}"
    );
    let merge_err = merge_clean_into_index(&d2f_opened, to_file_id).unwrap_err();
    assert!(
        matches!(merge_err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree in merge for dirty tracked file inside replaced dir, got: {merge_err:?}"
    );

    // --- B. File-to-directory negative cases ---
    let f2d_repo = tmp.path().join("f2d-dirty");
    fs::create_dir(&f2d_repo).unwrap();
    run_git(&f2d_repo, &["init", "-b", "main"]);
    fs::write(f2d_repo.join("foo"), "tracked-file\n").unwrap();
    run_git(&f2d_repo, &["add", "foo"]);
    run_git(&f2d_repo, &["commit", "-m", "base file"]);

    run_git(&f2d_repo, &["checkout", "-b", "to-dir"]);
    fs::remove_file(f2d_repo.join("foo")).unwrap();
    fs::create_dir(f2d_repo.join("foo")).unwrap();
    fs::write(f2d_repo.join("foo/bar"), "in-dir\n").unwrap();
    fs::create_dir(f2d_repo.join("untracked_blocker")).unwrap();
    fs::write(f2d_repo.join("untracked_blocker/child"), "child\n").unwrap();
    run_git(&f2d_repo, &["add", "-A"]);
    run_git(&f2d_repo, &["commit", "-m", "replace file with dir"]);
    let to_dir_id =
        gix::ObjectId::from_hex(run_git(&f2d_repo, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    let to_dir_tree = open_fail_closed(&f2d_repo, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&f2d_repo, &["checkout", "main"]);
    fs::write(f2d_repo.join("unrelated.txt"), "ours\n").unwrap();
    run_git(&f2d_repo, &["add", "unrelated.txt"]);
    run_git(&f2d_repo, &["commit", "-m", "ours"]);
    let f2d_opened = open_fail_closed(&f2d_repo, &env, &OpenHooks::default()).unwrap();
    let f2d_ours_tree = f2d_opened
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // 1. Dirty tracked file being replaced by a directory -> DirtyWorktree.
    fs::write(f2d_repo.join("foo"), "dirty-file\n").unwrap();
    let err = sparse_checkout_trees(&f2d_opened, f2d_ours_tree, to_dir_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for dirty tracked file in file->dir transition, got: {err:?}"
    );
    let merge_err = merge_clean_into_index(&f2d_opened, to_dir_id).unwrap_err();
    assert!(
        matches!(merge_err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree in merge for dirty tracked file in file->dir transition, got: {merge_err:?}"
    );
    assert!(!f2d_opened.git_dir.join("MERGE_HEAD").exists());
    fs::write(f2d_repo.join("foo"), "tracked-file\n").unwrap();

    // 2. Untracked regular file blocking a newly added directory -> rejected without
    //    overwriting the untracked file.
    fs::write(f2d_repo.join("untracked_blocker"), "do-not-overwrite\n").unwrap();
    let err = sparse_checkout_trees(&f2d_opened, f2d_ours_tree, to_dir_tree).unwrap_err();
    assert!(
        err.to_string().contains("non-directory parent"),
        "expected non-directory parent refusal for untracked blocker, got: {err}"
    );
    assert_eq!(
        fs::read_to_string(f2d_repo.join("untracked_blocker")).unwrap(),
        "do-not-overwrite\n"
    );
}

struct CoreSymlinksFalseFixture {
    repo_dir: PathBuf,
    env: DiscoveryEnv,
    ours_tree: gix::ObjectId,
    theirs_tree: gix::ObjectId,
    theirs_commit_id: gix::ObjectId,
}

fn init_core_symlinks_false_fixture(tmp: &TempDir) -> CoreSymlinksFalseFixture {
    let env = clean_env(tmp.path());
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "core.autocrlf", "true"]);
    run_git(&repo_dir, &["config", "core.filemode", "true"]);
    run_git(&repo_dir, &["config", "filter.ext.clean", "false"]);
    run_git(&repo_dir, &["config", "filter.ext.smudge", "false"]);

    // Enable CRLF text conversion globally AND attach working-tree-encoding +
    // external filter attributes specifically to `link*` so that any accidental
    // clean/smudge filtering of symlink target bytes is immediately caught.
    fs::write(
        repo_dir.join(".gitattributes"),
        "* text\nlink* text eol=crlf working-tree-encoding=UTF-16 filter=ext\n",
    )
    .unwrap();
    fs::write(repo_dir.join("note.txt"), "line1\nline2\nline3\nline4\n").unwrap();
    symlink("dir/v1\ntarget", repo_dir.join("link_item")).unwrap();
    run_git(
        &repo_dir,
        &["add", ".gitattributes", "note.txt", "link_item"],
    );
    run_git(&repo_dir, &["commit", "-m", "base"]);

    // Create a branch `theirs` updating the tracked symlink target (also with `\n`)
    // and making a non-conflicting edit to `note.txt`.
    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::remove_file(repo_dir.join("link_item")).unwrap();
    symlink("dir/v2\ntarget-updated", repo_dir.join("link_item")).unwrap();
    fs::write(
        repo_dir.join("note.txt"),
        "line1\nline2\nline3\ntheirs-line4\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "link_item", "note.txt"]);
    run_git(&repo_dir, &["commit", "-m", "theirs update"]);
    let theirs_commit_id =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    let theirs_tree = open_fail_closed(&repo_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Advance `main` with a non-conflicting edit to `note.txt`.
    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(
        repo_dir.join("note.txt"),
        "ours-line1\nline2\nline3\nline4\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "note.txt"]);
    run_git(&repo_dir, &["commit", "-m", "ours update"]);

    // Disable symlinks and re-checkout `main` via Git so the worktree has
    // symlink-as-regular-file materialization on disk.
    run_git(&repo_dir, &["config", "core.symlinks", "false"]);
    fs::remove_file(repo_dir.join("link_item")).unwrap();
    fs::remove_file(repo_dir.join("note.txt")).unwrap();
    run_git(&repo_dir, &["checkout", "--", "link_item", "note.txt"]);
    let initial_meta = fs::symlink_metadata(repo_dir.join("link_item")).unwrap();
    assert!(
        initial_meta.file_type().is_file() && !initial_meta.file_type().is_symlink(),
        "git checkout under core.symlinks=false should materialize a regular file"
    );
    assert_eq!(
        fs::read(repo_dir.join("link_item")).unwrap(),
        b"dir/v1\ntarget"
    );
    assert_eq!(
        fs::read(repo_dir.join("note.txt")).unwrap(),
        b"ours-line1\r\nline2\r\nline3\r\nline4\r\n"
    );

    let ours_tree = open_fail_closed(&repo_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    CoreSymlinksFalseFixture {
        repo_dir,
        env,
        ours_tree,
        theirs_tree,
        theirs_commit_id,
    }
}

#[test]
fn core_symlinks_false_worktree_add_materializes_raw_symlink_bytes() {
    let tmp = TempDir::new().unwrap();
    let fx = init_core_symlinks_false_fixture(&tmp);
    let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();

    // `add_attached_worktree` under `core.symlinks = false` materializes the
    // symlink as a plain regular file with raw target bytes (no CRLF, no UTF-16,
    // no external filter error), while still applying CRLF to regular text files.
    let wt_attached = tmp.path().join("wt-attached");
    add_attached_worktree(
        &opened,
        &fx.env,
        "wt-attached",
        &wt_attached,
        "refs/heads/theirs",
    )
    .unwrap();
    let wt_attached_link_meta = fs::symlink_metadata(wt_attached.join("link_item")).unwrap();
    assert!(
        wt_attached_link_meta.file_type().is_file()
            && !wt_attached_link_meta.file_type().is_symlink()
    );
    assert_eq!(
        fs::read(wt_attached.join("link_item")).unwrap(),
        b"dir/v2\ntarget-updated"
    );
    assert_eq!(
        fs::read(wt_attached.join("note.txt")).unwrap(),
        b"line1\r\nline2\r\nline3\r\ntheirs-line4\r\n"
    );
    let wt_attached_opened =
        open_fail_closed(&wt_attached, &fx.env, &OpenHooks::default()).unwrap();
    let wt_attached_index = wt_attached_opened.repo.open_index().unwrap();
    assert_eq!(
        wt_attached_index
            .entry_by_path("link_item".into())
            .expect("link_item index entry")
            .mode,
        gix::index::entry::Mode::SYMLINK
    );
    assert_eq!(
        run_git(&wt_attached, &["status", "--porcelain"]).trim(),
        "",
        "attached worktree materialized under core.symlinks=false must be clean to git"
    );

    // `add_detached_worktree_with_committer` behaves identically under `core.symlinks = false`.
    let wt_detached = tmp.path().join("wt-detached");
    let committer = ActorSignature {
        name: "Tester".to_string(),
        email: "tester@example.invalid".to_string(),
        unix_seconds: 1_700_000_300,
        offset_minutes: 0,
    };
    add_detached_worktree_with_committer(
        &opened,
        &fx.env,
        "wt-detached",
        &wt_detached,
        fx.theirs_commit_id,
        &committer,
        None,
    )
    .unwrap();
    let wt_detached_link_meta = fs::symlink_metadata(wt_detached.join("link_item")).unwrap();
    assert!(
        wt_detached_link_meta.file_type().is_file()
            && !wt_detached_link_meta.file_type().is_symlink()
    );
    assert_eq!(
        fs::read(wt_detached.join("link_item")).unwrap(),
        b"dir/v2\ntarget-updated"
    );
    assert_eq!(
        fs::read(wt_detached.join("note.txt")).unwrap(),
        b"line1\r\nline2\r\nline3\r\ntheirs-line4\r\n"
    );
    assert_eq!(
        run_git(&wt_detached, &["status", "--porcelain"]).trim(),
        "",
        "detached worktree materialized under core.symlinks=false must be clean to git"
    );
}

#[test]
fn core_symlinks_false_sparse_checkout_roundtrip_bypasses_filters_and_filemode() {
    let tmp = TempDir::new().unwrap();
    let fx = init_core_symlinks_false_fixture(&tmp);
    let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();

    // `sparse_checkout_trees` accepts a clean symlink-as-file (even if +x is set
    // under `core.filemode = true`) and writes the updated target verbatim without
    // CRLF/encoding/external filters.
    fs::set_permissions(
        fx.repo_dir.join("link_item"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    sparse_checkout_trees(&opened, fx.ours_tree, fx.theirs_tree).unwrap();
    let checked_out_meta = fs::symlink_metadata(fx.repo_dir.join("link_item")).unwrap();
    assert!(checked_out_meta.file_type().is_file() && !checked_out_meta.file_type().is_symlink());
    assert_eq!(
        fs::read(fx.repo_dir.join("link_item")).unwrap(),
        b"dir/v2\ntarget-updated"
    );
    assert_eq!(
        fs::read(fx.repo_dir.join("note.txt")).unwrap(),
        b"line1\r\nline2\r\nline3\r\ntheirs-line4\r\n"
    );

    // Reverse checkout back to `ours_tree` also succeeds cleanly.
    sparse_checkout_trees(&opened, fx.theirs_tree, fx.ours_tree).unwrap();
    assert!(
        fs::symlink_metadata(fx.repo_dir.join("link_item"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read(fx.repo_dir.join("link_item")).unwrap(),
        b"dir/v1\ntarget"
    );
    assert_eq!(
        run_git(&fx.repo_dir, &["status", "--porcelain"]).trim(),
        "",
        "worktree after sparse_checkout_trees under core.symlinks=false must be clean to git"
    );
}

#[test]
fn core_symlinks_false_rejects_dirty_symlink_file_and_merges_clean_symlink() {
    let tmp = TempDir::new().unwrap();
    let fx = init_core_symlinks_false_fixture(&tmp);
    let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();

    // Dirty symlink-as-file (e.g. LF changed to CRLF) MUST be rejected because
    // symlink target bytes are hashed raw without clean filters.
    fs::write(fx.repo_dir.join("link_item"), b"dir/v1\r\ntarget").unwrap();
    let dirty_checkout = sparse_checkout_trees(&opened, fx.ours_tree, fx.theirs_tree).unwrap_err();
    assert!(
        matches!(dirty_checkout, SparseMergeError::DirtyWorktree(ref msg) if msg.contains("dirty path")),
        "expected dirty path refusal for CRLF-modified symlink-as-file, got: {dirty_checkout:?}"
    );
    let dirty_merge = merge_clean_into_index(&opened, fx.theirs_commit_id).unwrap_err();
    assert!(
        matches!(dirty_merge, SparseMergeError::DirtyWorktree(ref msg) if msg.contains("dirty path")),
        "expected dirty path refusal in merge for CRLF-modified symlink-as-file, got: {dirty_merge:?}"
    );
    assert!(!opened.git_dir.join("MERGE_HEAD").exists());

    // Restore exact raw symlink bytes and verify `merge_clean_into_index` succeeds cleanly.
    fs::write(fx.repo_dir.join("link_item"), b"dir/v1\ntarget").unwrap();
    merge_clean_into_index(&opened, fx.theirs_commit_id).unwrap();
    let merged_meta = fs::symlink_metadata(fx.repo_dir.join("link_item")).unwrap();
    assert!(merged_meta.file_type().is_file() && !merged_meta.file_type().is_symlink());
    assert_eq!(
        fs::read(fx.repo_dir.join("link_item")).unwrap(),
        b"dir/v2\ntarget-updated"
    );
    assert_eq!(
        fs::read(fx.repo_dir.join("note.txt")).unwrap(),
        b"ours-line1\r\nline2\r\nline3\r\ntheirs-line4\r\n"
    );
    let merged_index = opened.repo.open_index().unwrap();
    assert_eq!(
        merged_index
            .entry_by_path("link_item".into())
            .expect("merged link_item index entry")
            .mode,
        gix::index::entry::Mode::SYMLINK
    );
    assert_eq!(
        run_git(&fx.repo_dir, &["status", "--porcelain"]),
        "M  link_item\nM  note.txt\n",
        "merged worktree under core.symlinks=false must have only staged merge changes"
    );
}

#[test]
fn core_symlinks_true_rejects_regular_file_at_tracked_symlink_path() {
    let tmp = TempDir::new().unwrap();
    let fx = init_core_symlinks_false_fixture(&tmp);

    // Under `core.symlinks = true`, a regular file at a tracked symlink path
    // is still rejected as a changed file type even when its bytes match.
    run_git(&fx.repo_dir, &["config", "core.symlinks", "true"]);
    let opened_symlinks_on =
        open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
    assert!(
        fs::symlink_metadata(fx.repo_dir.join("link_item"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read(fx.repo_dir.join("link_item")).unwrap(),
        b"dir/v1\ntarget"
    );
    let type_err =
        sparse_checkout_trees(&opened_symlinks_on, fx.ours_tree, fx.theirs_tree).unwrap_err();
    assert!(
        matches!(type_err, SparseMergeError::DirtyWorktree(ref msg) if msg.contains("changed file type")),
        "expected changed file type refusal when core.symlinks=true, got: {type_err:?}"
    );
}

#[test]
fn merge_preflight_quarantines_blobs_across_loose_packed_alternate() {
    let cases = [
        ("loose", "driver"),
        ("packed", "driver"),
        ("alternate", "driver"),
        ("loose", "filter"),
    ];

    for (layout, rejection) in cases {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_git_repo(&repo_dir, false);
        let attrs = if rejection == "driver" {
            "z.txt merge=custom\n"
        } else {
            "z.txt filter=custom\n"
        };
        let base_text = "one\ntwo\nthree\nfour\nfive\n";
        let left_text = "left\ntwo\nthree\nfour\nfive\n";
        let right_text = "one\ntwo\nthree\nfour\nright\n";
        let merged_text = "left\ntwo\nthree\nfour\nright\n";
        let merged_id = gix::objs::compute_hash(
            gix::hash::Kind::Sha1,
            gix::objs::Kind::Blob,
            merged_text.as_bytes(),
        )
        .unwrap();

        commit_files(
            &repo_dir,
            &[
                (".gitattributes", attrs),
                ("a.txt", base_text),
                ("z.txt", base_text),
            ],
            "base",
        );
        run_git(&repo_dir, &["checkout", "-b", "source"]);
        let right = commit_files(
            &repo_dir,
            &[("a.txt", right_text), ("z.txt", right_text)],
            "right",
        );
        run_git(&repo_dir, &["checkout", "main"]);
        let _left = commit_files(
            &repo_dir,
            &[("a.txt", left_text), ("z.txt", left_text)],
            "left",
        );

        let cfg_key = if rejection == "driver" {
            "merge.custom.driver"
        } else {
            "filter.custom.smudge"
        };
        run_git(&repo_dir, &["config", cfg_key, "never-execute-this"]);

        let mut alt_dir_guard: Option<TempDir> = None;
        let mut snap_roots: Vec<PathBuf> = vec![repo_dir.clone()];
        if layout == "packed" {
            run_git(&repo_dir, &["gc", "--prune=now"]);
        } else if layout == "alternate" {
            let alt = TempDir::new().unwrap();
            let alt_objs = alt.path().join("objects");
            fs::rename(repo_dir.join(".git/objects"), &alt_objs).unwrap();
            fs::create_dir_all(repo_dir.join(".git/objects/info")).unwrap();
            fs::write(
                repo_dir.join(".git/objects/info/alternates"),
                format!("{}\n", alt_objs.display()),
            )
            .unwrap();
            snap_roots.push(alt_objs);
            alt_dir_guard = Some(alt);
        }

        let snap_refs: Vec<&Path> = snap_roots.iter().map(PathBuf::as_path).collect();
        let before = snapshot_tree(&snap_refs);

        let opened = open_default(&repo_dir);
        let err = merge_clean_into_index(&opened, right).unwrap_err();
        let err_s = err.to_string();
        assert!(
            err_s.contains("z.txt")
                && (err_s.contains("external merge driver") || err_s.contains("external filter")),
            "{layout}/{rejection}: unexpected error: {err_s}"
        );
        assert_eq!(
            before,
            snapshot_tree(&snap_refs),
            "{layout}/{rejection}: refusal mutated ODB/worktree/index/mtimes!"
        );
        assert!(
            opened.repo.try_find_object(merged_id).unwrap().is_none(),
            "{layout}/{rejection}: quarantined blob leaked into live ODB!"
        );

        // Clearing the driver lets the real merge succeed and persist the blob!
        run_git(&repo_dir, &["config", "--unset", cfg_key]);
        let opened2 = open_default(&repo_dir);
        merge_clean_into_index(&opened2, right).unwrap();
        let persisted = opened2.repo.find_blob(merged_id).unwrap();
        assert_eq!(persisted.data.as_bstr(), merged_text.as_bytes().as_bstr());
        drop(alt_dir_guard);
    }
}

fn seed_merge_case_repo(
    repo_dir: &Path,
    base_files: &[(&str, &str)],
    right_removes: &[&str],
    right_files: &[(&str, &str)],
    left_files: &[(&str, &str)],
) -> (gix::ObjectId, String) {
    let repo = gix::init(repo_dir).unwrap();
    fs::write(repo_dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let sig = gix::actor::Signature {
        name: "Test".into(),
        email: "test@example.invalid".into(),
        time: gix::date::Time::new(1700000000, 0),
    };
    let make_commit = |parent: Option<gix::ObjectId>,
                       removes: &[&str],
                       files: &[(&str, &str)],
                       msg: &str|
     -> gix::ObjectId {
        let base_tree = match parent {
            Some(p) => repo.find_commit(p).unwrap().tree_id().unwrap().detach(),
            None => gix::ObjectId::empty_tree(repo.object_hash()),
        };
        let mut editor = repo.edit_tree(base_tree).unwrap();
        for &rel in removes {
            editor.remove(rel).unwrap();
        }
        for &(rel, content) in files {
            let blob_id = repo.write_blob(content.as_bytes()).unwrap().detach();
            editor
                .upsert(rel, gix::objs::tree::EntryKind::Blob, blob_id)
                .unwrap();
        }
        let tree_id = editor.write().unwrap().detach();
        let parents: Vec<gix::ObjectId> = parent.into_iter().collect();
        let commit = gix::objs::Commit {
            tree: tree_id,
            parents: parents.into(),
            author: sig.clone(),
            committer: sig.clone(),
            encoding: None,
            message: msg.into(),
            extra_headers: Vec::new(),
        };
        repo.write_object(commit).unwrap().detach()
    };

    let base = make_commit(None, &[], base_files, "base");
    let right = make_commit(Some(base), right_removes, right_files, "right");
    let left = make_commit(Some(base), &[], left_files, "left");

    fs::create_dir_all(repo_dir.join(".git/refs/heads")).unwrap();
    fs::write(repo_dir.join(".git/refs/heads/main"), format!("{left}\n")).unwrap();
    fs::write(
        repo_dir.join(".git/refs/heads/source"),
        format!("{right}\n"),
    )
    .unwrap();

    let left_tree = repo.find_commit(left).unwrap().tree().unwrap();
    for entry in left_tree.iter() {
        let entry = entry.unwrap();
        let name = entry.filename().to_str().unwrap();
        let blob = repo.find_blob(entry.object_id()).unwrap();
        fs::write(repo_dir.join(name), &blob.data).unwrap();
    }
    let state =
        gix::index::State::from_tree(&left_tree.id, &repo.objects, Default::default()).unwrap();
    let mut index_file = gix::index::File::from_state(state, repo_dir.join(".git/index"));
    index_file
        .write(Default::default(), Default::default())
        .unwrap();

    let base_config = fs::read_to_string(repo_dir.join(".git/config")).unwrap();
    (right, base_config)
}

#[test]
fn merge_preflight_default_builtin_shadowing_and_renames() {
    // 1. `merge.default` shadowing across custom + all three builtins shares one
    //    commit graph and varies only `.git/config`.
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("default-repo");
        let (right, base_config) = seed_merge_case_repo(
            &repo_dir,
            &[
                (".gitattributes", ""),
                ("content", "one\ntwo\nthree\nfour\nfive\n"),
            ],
            &[],
            &[("content", "one\ntwo\nthree\nfour\nright\n")],
            &[("content", "left\ntwo\nthree\nfour\nfive\n")],
        );
        for driver in ["custom", "text", "binary", "union"] {
            fs::write(
                repo_dir.join(".git/config"),
                format!(
                    "{base_config}\n[merge \"{driver}\"]\n\tdriver = never-run\n[merge]\n\tdefault = {driver}\n"
                ),
            )
            .unwrap();
            let opened = open_default(&repo_dir);
            let before = snapshot_tree(&[&repo_dir]);
            let err = merge_clean_into_index(&opened, right).unwrap_err();
            assert!(
                matches!(err, SparseMergeError::ExternalMergeDriver { .. }),
                "{driver}/default: expected ExternalMergeDriver, got: {err}"
            );
            assert_eq!(before, snapshot_tree(&[&repo_dir]));
        }
    }

    // 2. Named `merge=<driver>`, boolean `merge`, and one-sided change cases.
    let cases = [
        ("custom", "named"),
        ("text", "named"),
        ("binary", "named"),
        ("union", "named"),
        ("custom", "boolean"),
        ("custom", "one-sided"),
    ];
    for (driver, attr) in cases {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let attrs = match attr {
            "named" | "one-sided" => format!("content merge={driver}\n"),
            "boolean" => "content merge\n".to_string(),
            _ => unreachable!(),
        };
        let left_files: &[(&str, &str)] = if attr == "one-sided" {
            &[("unrelated", "left\n")]
        } else {
            &[("content", "left\ntwo\nthree\nfour\nfive\n")]
        };
        let (right, base_config) = seed_merge_case_repo(
            &repo_dir,
            &[
                (".gitattributes", &attrs),
                ("content", "one\ntwo\nthree\nfour\nfive\n"),
            ],
            &[],
            &[("content", "one\ntwo\nthree\nfour\nright\n")],
            left_files,
        );
        fs::write(
            repo_dir.join(".git/config"),
            format!(
                "{base_config}\n[merge \"{driver}\"]\n\tdriver = never-run\n[merge]\n\tdefault = {driver}\n"
            ),
        )
        .unwrap();

        let opened = open_default(&repo_dir);
        if attr == "boolean" || attr == "one-sided" {
            merge_clean_into_index(&opened, right)
                .unwrap_or_else(|e| panic!("{driver}/{attr} should succeed: {e}"));
        } else {
            let before = snapshot_tree(&[&repo_dir]);
            let err = merge_clean_into_index(&opened, right).unwrap_err();
            assert!(
                matches!(err, SparseMergeError::ExternalMergeDriver { .. }),
                "{driver}/{attr}: expected ExternalMergeDriver, got: {err}"
            );
            assert_eq!(before, snapshot_tree(&[&repo_dir]));
        }
    }

    // 3. Rename destination attribute path check!
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("rename-repo");
    let body = "stable line\n".repeat(30);
    let right_body = format!("{body}right\n");
    let left_body = format!("left\n{body}");
    let (right, base_config) = seed_merge_case_repo(
        &repo_dir,
        &[
            (".gitattributes", "renamed merge=custom\n"),
            ("original", &body),
        ],
        &["original"],
        &[("renamed", &right_body)],
        &[("original", &left_body)],
    );
    fs::write(
        repo_dir.join(".git/config"),
        format!("{base_config}\n[merge \"custom\"]\n\tdriver = never-run\n"),
    )
    .unwrap();

    let opened = open_default(&repo_dir);
    let err = merge_clean_into_index(&opened, right).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::ExternalMergeDriver { ref path, ref driver } if path == "renamed" && driver == "custom"),
        "expected rename destination external driver refusal, got: {err}"
    );
}

#[test]
fn merge_preflight_simultaneous_rename_and_add_at_same_path() {
    let body = "stable line\n".repeat(30);
    let right_moved_body = format!("{body}right\n");
    let left_body = format!("left\n{body}");

    // 1. `theirs` moves `a`'s content to `b` AND writes a new file at `a` while
    //    `ours` modifies `a`. With `a merge=custom`, preflight must refuse `a`
    //    under both default `merge.renames = true` and `merge.renames = copies`
    //    without letting the `a -> b` copy/rename overwrite `a`.
    for merge_renames in ["true", "copies"] {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("rename-and-add-a");
        let (right, base_config) = seed_merge_case_repo(
            &repo_dir,
            &[(".gitattributes", "a merge=custom\n"), ("a", &body)],
            &[],
            &[("a", "brand new a on theirs\n"), ("b", &right_moved_body)],
            &[("a", &left_body)],
        );
        fs::write(
            repo_dir.join(".git/config"),
            format!(
                "{base_config}\n[merge]\n\trenames = {merge_renames}\n[merge \"custom\"]\n\tdriver = never-run\n"
            ),
        )
        .unwrap();

        let opened = open_default(&repo_dir);
        let before = snapshot_tree(&[&repo_dir]);
        let err = merge_clean_into_index(&opened, right).unwrap_err();
        assert!(
            matches!(err, SparseMergeError::ExternalMergeDriver { ref path, ref driver } if path == "a" && driver == "custom"),
            "merge.renames={merge_renames}: expected ExternalMergeDriver on 'a', got: {err}"
        );
        assert_eq!(before, snapshot_tree(&[&repo_dir]));
    }

    // 2. Under `merge.renames = copies`, `diff_tree_to_tree(base, theirs)` emits
    //    BOTH `Rewrite { source_location: "a", location: "b", copy: true }` AND
    //    `Modification { location: "a" }`. When `ours` also adds `b` with
    //    `b merge=custom`, preflight must preserve BOTH entries instead of letting
    //    `Modification("a")` overwrite `Rewrite("a" -> "b")` under key `"a"`.
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("rename-and-add-b");
        let (right, base_config) = seed_merge_case_repo(
            &repo_dir,
            &[(".gitattributes", "b merge=custom\n"), ("a", &body)],
            &[],
            &[("a", "brand new a on theirs\n"), ("b", &right_moved_body)],
            &[("b", "independent b on ours\n")],
        );
        fs::write(
            repo_dir.join(".git/config"),
            format!(
                "{base_config}\n[merge]\n\trenames = copies\n[merge \"custom\"]\n\tdriver = never-run\n"
            ),
        )
        .unwrap();

        let opened = open_default(&repo_dir);
        let before = snapshot_tree(&[&repo_dir]);
        let err = merge_clean_into_index(&opened, right).unwrap_err();
        assert!(
            matches!(err, SparseMergeError::ExternalMergeDriver { ref path, ref driver } if path == "b" && driver == "custom"),
            "expected ExternalMergeDriver on 'b', got: {err}"
        );
        assert_eq!(before, snapshot_tree(&[&repo_dir]));
    }
}

#[test]
fn merge_preflight_honors_merge_renames_over_diff_renames() {
    let body = "stable line\n".repeat(30);
    let right_body = format!("{body}right\n");
    let left_body = format!("left\n{body}");

    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("merge-renames-alignment");
    let (right, base_config) = seed_merge_case_repo(
        &repo_dir,
        &[
            (".gitattributes", "renamed merge=custom\n"),
            ("original", &body),
        ],
        &["original"],
        &[("renamed", &right_body)],
        &[("original", &left_body)],
    );

    // 1. `diff.renames = false` with `merge.renames = true`: `gix_merge::tree`
    //    tracks the rename `original -> renamed`, so preflight MUST also track
    //    it and refuse the external merge driver on `renamed`.
    fs::write(
        repo_dir.join(".git/config"),
        format!(
            "{base_config}\n[diff]\n\trenames = false\n[merge]\n\trenames = true\n[merge \"custom\"]\n\tdriver = never-run\n"
        ),
    )
    .unwrap();
    let opened = open_default(&repo_dir);
    let before = snapshot_tree(&[&repo_dir]);
    let err = merge_clean_into_index(&opened, right).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::ExternalMergeDriver { ref path, ref driver } if path == "renamed" && driver == "custom"),
        "diff.renames=false + merge.renames=true: expected ExternalMergeDriver on 'renamed', got: {err}"
    );
    assert_eq!(before, snapshot_tree(&[&repo_dir]));

    // 2. Conversely, `diff.renames = true` with `merge.renames = false`:
    //    `gix_merge::tree` does NOT track renames (so `original` is a
    //    modify/delete conflict and `renamed` is an independent addition),
    //    so preflight must align with `merge.renames = false` and let the
    //    merge report a conflict rather than an external driver on `renamed`.
    fs::write(
        repo_dir.join(".git/config"),
        format!(
            "{base_config}\n[diff]\n\trenames = true\n[merge]\n\trenames = false\n[merge \"custom\"]\n\tdriver = never-run\n"
        ),
    )
    .unwrap();
    let opened = open_default(&repo_dir);
    let before = snapshot_tree(&[&repo_dir]);
    let err = merge_clean_into_index(&opened, right).unwrap_err();
    assert_eq!(
        err,
        SparseMergeError::Conflict,
        "diff.renames=true + merge.renames=false: expected Conflict, got: {err}"
    );
    assert_eq!(before, snapshot_tree(&[&repo_dir]));
}

fn setup_sparse_repo(tmp: &TempDir, patterns: &str) -> (PathBuf, gix::ObjectId) {
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let base = commit_files(
        &repo_dir,
        &[
            ("keep/file", "base\n"),
            ("omit/file", "base\n"),
            ("assumed", "base\n"),
            ("unrelated", "base\n"),
        ],
        "base",
    );
    run_git(&repo_dir, &["config", "core.sparseCheckout", "true"]);
    fs::create_dir_all(repo_dir.join(".git/info")).unwrap();
    fs::write(repo_dir.join(".git/info/sparse-checkout"), patterns).unwrap();
    run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);
    run_git(
        &repo_dir,
        &["update-index", "--assume-unchanged", "assumed"],
    );
    (repo_dir, base)
}

#[test]
fn sparse_merge_refuses_conflict_outside_sparse_selection_without_materializing() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, _base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::create_dir_all(repo_dir.join("omit")).unwrap();
    fs::write(repo_dir.join("omit/file"), "theirs\n").unwrap();
    run_git(&repo_dir, &["add", "--sparse", "omit/file"]);
    run_git(&repo_dir, &["commit", "-m", "theirs"]);
    let theirs =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    run_git(&repo_dir, &["checkout", "main"]);
    fs::create_dir_all(repo_dir.join("omit")).unwrap();
    fs::write(repo_dir.join("omit/file"), "ours\n").unwrap();
    run_git(&repo_dir, &["add", "--sparse", "omit/file"]);
    run_git(&repo_dir, &["commit", "-m", "ours"]);
    run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);
    assert!(!repo_dir.join("omit/file").exists());

    let idx_before = fs::read(repo_dir.join(".git/index")).unwrap();
    let opened = open_default(&repo_dir);
    let err = merge_clean_into_index(&opened, theirs).unwrap_err();
    assert_eq!(err, SparseMergeError::Conflict);
    assert!(
        !repo_dir.join("omit/file").exists(),
        "omitted conflict materialized!"
    );
    assert_eq!(idx_before, fs::read(repo_dir.join(".git/index")).unwrap());
    assert!(!repo_dir.join(".git/MERGE_HEAD").exists());
}

#[test]
fn sparse_merge_refuses_dirty_hidden_file_without_mutating_index() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, _base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::create_dir_all(repo_dir.join("omit")).unwrap();
    fs::write(repo_dir.join("omit/file"), "theirs\n").unwrap();
    run_git(&repo_dir, &["add", "--sparse", "omit/file"]);
    run_git(&repo_dir, &["commit", "-m", "theirs"]);
    let theirs =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    run_git(&repo_dir, &["checkout", "main"]);
    run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);
    fs::create_dir_all(repo_dir.join("omit")).unwrap();
    fs::write(repo_dir.join("omit/file"), "precious\n").unwrap();

    let idx_before = fs::read(repo_dir.join(".git/index")).unwrap();
    let opened = open_default(&repo_dir);
    let err = merge_clean_into_index(&opened, theirs).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "got: {err}"
    );
    assert_eq!(idx_before, fs::read(repo_dir.join(".git/index")).unwrap());
    assert!(!repo_dir.join(".git/MERGE_HEAD").exists());
}

#[test]
fn sparse_merge_updates_selected_files_and_preserves_skip_worktree_and_assume_valid() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, _base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::write(repo_dir.join("keep/file"), "from-theirs\n").unwrap();
    fs::create_dir_all(repo_dir.join("omit")).unwrap();
    fs::write(repo_dir.join("omit/file"), "from-theirs-omitted\n").unwrap();
    run_git(&repo_dir, &["add", "--sparse", "keep/file", "omit/file"]);
    run_git(&repo_dir, &["commit", "-m", "theirs"]);
    let theirs =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    run_git(&repo_dir, &["checkout", "main"]);
    run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);
    run_git(
        &repo_dir,
        &["update-index", "--assume-unchanged", "assumed"],
    );

    let opened = open_default(&repo_dir);
    merge_clean_into_index(&opened, theirs).unwrap();
    assert_eq!(
        fs::read_to_string(repo_dir.join("keep/file")).unwrap(),
        "from-theirs\n"
    );
    assert!(
        !repo_dir.join("omit/file").exists(),
        "omitted file must stay omitted!"
    );
    assert!(repo_dir.join(".git/MERGE_HEAD").exists());

    let idx = opened.repo.open_index().unwrap();
    let omit_entry = idx.entry_by_path("omit/file".into()).unwrap();
    assert!(omit_entry.flags.contains(Flags::SKIP_WORKTREE));
    let assumed_entry = idx.entry_by_path("assumed".into()).unwrap();
    assert!(assumed_entry.flags.contains(Flags::ASSUME_VALID));
}

#[test]
fn sparse_checkout_expands_and_contracts_patterns_and_rejects_symlink_file() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
    let base_tree = open_default(&repo_dir)
        .repo
        .find_commit(base)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Expand `/omit/`, contract `/keep/`.
    fs::write(
        repo_dir.join(".git/info/sparse-checkout"),
        "/*\n!/*/\n/omit/\n",
    )
    .unwrap();
    let opened = open_default(&repo_dir);
    sparse_checkout_trees(&opened, base_tree, base_tree).unwrap();
    assert_eq!(
        fs::read_to_string(repo_dir.join("omit/file")).unwrap(),
        "base\n"
    );
    assert!(!repo_dir.join("keep/file").exists());

    // Symlink at info/sparse-checkout must be rejected.
    let real_p = tmp.path().join("real-sparse");
    fs::write(&real_p, "/*\n").unwrap();
    fs::remove_file(repo_dir.join(".git/info/sparse-checkout")).unwrap();
    std::os::unix::fs::symlink(&real_p, repo_dir.join(".git/info/sparse-checkout")).unwrap();
    let err = sparse_checkout_trees(&opened, base_tree, base_tree).unwrap_err();
    assert!(err.to_string().contains("regular file"), "got: {err}");
}

#[test]
fn sparse_checkout_ignores_unknown_encoding_on_omitted_files() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, base) = setup_sparse_repo(&tmp, "/*\n!/*/\n/keep/\n");
    let opened = open_default(&repo_dir);
    let base_tree = opened
        .repo
        .find_commit(base)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Build target commit with unknown encoding on `omit/*` without checking out omit/*.
    run_git(&repo_dir, &["checkout", "-b", "enc-test"]);
    fs::write(
        repo_dir.join(".gitattributes"),
        "omit/* working-tree-encoding=UNKNOWN-TEST-ENCODING\n",
    )
    .unwrap();
    fs::write(repo_dir.join("keep/file"), "next\n").unwrap();
    run_git(&repo_dir, &["add", ".gitattributes", "keep/file"]);
    run_git(&repo_dir, &["commit", "-m", "unknown-enc-omitted"]);
    let next =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    run_git(&repo_dir, &["checkout", "main"]);
    run_git(&repo_dir, &["read-tree", "-mu", "HEAD"]);

    let opened2 = open_default(&repo_dir);
    let next_tree = opened2
        .repo
        .find_commit(next)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    sparse_checkout_trees(&opened2, base_tree, next_tree).unwrap();
    assert_eq!(
        fs::read_to_string(repo_dir.join("keep/file")).unwrap(),
        "next\n"
    );
}

#[test]
fn sparse_checkout_in_linked_worktree_reads_only_worktree_sparse_patterns() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let base = commit_files(
        &repo_dir,
        &[("keep/file", "base\n"), ("omit/file", "base\n")],
        "base",
    );
    run_git(&repo_dir, &["branch", "linked"]);
    let wt_dir = tmp.path().join("linked-wt");
    let opened_main = open_default(&repo_dir);
    add_attached_worktree(
        &opened_main,
        &clean_env_minimal(),
        "linked",
        &wt_dir,
        "refs/heads/linked",
    )
    .unwrap();

    fs::create_dir_all(repo_dir.join(".git/info")).unwrap();
    fs::write(repo_dir.join(".git/info/sparse-checkout"), "/omit/\n").unwrap();
    run_git(&repo_dir, &["config", "core.sparseCheckout", "true"]);

    let wt_git = repo_dir.join(".git/worktrees/linked");
    fs::create_dir_all(wt_git.join("info")).unwrap();
    fs::write(wt_git.join("info/sparse-checkout"), "/keep/\n").unwrap();

    let next = commit_tree_plumbing(
        &repo_dir,
        Some(base),
        &[("keep/new", "included\n"), ("omit/new", "excluded\n")],
        "next",
    );
    let opened_wt = open_default(&wt_dir);
    let base_tree = opened_wt
        .repo
        .find_commit(base)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let next_tree = opened_wt
        .repo
        .find_commit(next)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    sparse_checkout_trees(&opened_wt, base_tree, next_tree).unwrap();
    assert_eq!(
        fs::read_to_string(wt_dir.join("keep/new")).unwrap(),
        "included\n"
    );
    assert!(
        !wt_dir.join("omit/new").exists(),
        "used common sparse patterns!"
    );
}

#[test]
fn sparse_merge_handles_case_only_rename_under_ignore_case() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("case-repo");
    init_git_repo(&repo_dir, false);
    run_git(&repo_dir, &["config", "core.ignoreCase", "true"]);
    commit_files(&repo_dir, &[("Case.txt", "hello\n")], "base");
    run_git(&repo_dir, &["checkout", "-b", "rename-branch"]);
    run_git(&repo_dir, &["mv", "Case.txt", "case.txt"]);
    run_git(&repo_dir, &["commit", "-m", "case-rename"]);
    let theirs =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    run_git(&repo_dir, &["checkout", "main"]);

    let opened = open_default(&repo_dir);
    merge_clean_into_index(&opened, theirs).unwrap();
    let idx = opened.repo.open_index().unwrap();
    assert!(idx.entry_by_path("case.txt".into()).is_some());
    assert!(idx.entry_by_path("Case.txt".into()).is_none());
    assert_eq!(
        fs::read_to_string(repo_dir.join("case.txt")).unwrap(),
        "hello\n"
    );
}

#[test]
fn merge_would_keep_tree_and_cleanup_allowlist() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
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
            &clean_env_minimal(),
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
            &clean_env_minimal(),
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
            &clean_env_minimal(),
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
            &clean_env_minimal(),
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
        &clean_env_minimal(),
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

/// Verify in-process criss-cross merge refusal on `main` (`m_main`) and
/// `task` (`m_task`), which share two distinct LCAs (`b_main` and `b_task`):
///
/// ```text
///     R (f.txt = "base\n")
///    / \
/// b_main b_task   (b_main: "main-side\n", b_task: "task-side\n")
///   |\ /|
///   | X |
///   |/ \|
/// m_main m_task   (m_main keeps "main-side\n", m_task keeps "task-side\n")
/// ```
fn assert_criss_cross_merge_api_refuses_multiple_merge_bases(main_lca_newer: bool) {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let (b_main, b_task, m_main, m_task) =
        build_criss_cross_history(&repo_dir, "main", "task", main_lca_newer);
    run_git(&repo_dir, &["reset", "--hard", &m_main.to_string()]);

    let opened = open_default(&repo_dir);
    // Confirm the graph really has two distinct LCAs and that `merge_base`
    // flips between `b_main` and `b_task` across the two orderings.
    let bases: Vec<_> = opened
        .repo
        .merge_bases_many(m_main, &[m_task])
        .unwrap()
        .into_iter()
        .map(|id| id.detach())
        .collect();
    assert_eq!(bases.len(), 2, "expected 2 LCAs, got {bases:?}");
    assert!(bases.contains(&b_main) && bases.contains(&b_task));
    let single_lca = opened
        .repo
        .merge_base(m_main, m_task)
        .unwrap()
        .unwrap()
        .detach();
    assert_eq!(
        single_lca,
        if main_lca_newer { b_main } else { b_task },
        "single-LCA ordering must flip across main_lca_newer={main_lca_newer}"
    );

    let objs_dir = repo_dir.join(".git/objects");
    let index_path = repo_dir.join(".git/index");
    let before = snapshot_tree(&[&repo_dir, &objs_dir, &index_path]);

    // `merge_clean_into_index` must fail closed without overwriting `main` or writing objects.
    let merge_err = merge_clean_into_index(&opened, m_task).unwrap_err();
    assert_eq!(
        merge_err,
        SparseMergeError::MultipleMergeBases,
        "main_lca_newer={main_lca_newer}, got: {merge_err}"
    );
    assert!(
        merge_err.to_string().contains("multiple merge bases"),
        "got: {merge_err}"
    );
    assert!(!opened.git_dir.join("MERGE_HEAD").exists());
    assert_eq!(
        fs::read_to_string(repo_dir.join("f.txt")).unwrap(),
        "main-side\n"
    );
    assert_eq!(
        before,
        snapshot_tree(&[&repo_dir, &objs_dir, &index_path]),
        "failed criss-cross merge must leave worktree, ODB, and index untouched"
    );

    // `merge_would_keep_tree` must also fail closed in both checked-out and unchecked-out modes.
    for checked_out in [true, false] {
        let err = merge_would_keep_tree(
            &opened,
            &clean_env_minimal(),
            m_task,
            m_main,
            "refs/heads/main",
            checked_out,
        )
        .unwrap_err();
        assert!(
            err.contains("multiple merge bases"),
            "main_lca_newer={main_lca_newer} checked_out={checked_out} got: {err}"
        );
    }
}

/// Verify end-to-end `tasks merge` CLI refuses a criss-cross merge without
/// silently overwriting `main`.
fn assert_criss_cross_merge_cli_refuses_multiple_merge_bases(main_lca_newer: bool) {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "XCR", Some("main"), true);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Criss-cross task", "--body", "b"],
    );
    assert_eq!(code, 0, "create failed: {err}");

    let (_, _, m_main, m_task) =
        build_criss_cross_history(&repo_dir, "main", "task/xcr-1", main_lca_newer);
    run_git(&repo_dir, &["reset", "--hard", &m_main.to_string()]);
    let wt = fs::canonicalize(tmp.path()).unwrap().join("wt-xcr-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt.to_str().unwrap(), "task/xcr-1"],
    );

    let (code, _, err) = invoke_cli(&repo_dir, &home, &["merge", "1"]);
    assert_ne!(
        code, 0,
        "tasks merge must refuse criss-cross merge (main_lca_newer={main_lca_newer})"
    );
    assert!(
        err.contains("multiple merge bases"),
        "expected multiple merge bases diagnostic (main_lca_newer={main_lca_newer}), got: {err}"
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/main"]).trim(),
        m_main.to_string(),
        "main ref must remain untouched"
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/xcr-1"]).trim(),
        m_task.to_string(),
        "task branch ref must remain untouched"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("f.txt")).unwrap(),
        "main-side\n",
        "main worktree must not be silently overwritten"
    );
}

#[test]
fn criss_cross_merge_api_refuses_multiple_merge_bases_when_main_lca_newer() {
    assert_criss_cross_merge_api_refuses_multiple_merge_bases(true);
}

#[test]
fn criss_cross_merge_api_refuses_multiple_merge_bases_when_task_lca_newer() {
    assert_criss_cross_merge_api_refuses_multiple_merge_bases(false);
}

#[test]
fn criss_cross_merge_cli_refuses_multiple_merge_bases_when_main_lca_newer() {
    assert_criss_cross_merge_cli_refuses_multiple_merge_bases(true);
}

#[test]
fn criss_cross_merge_cli_refuses_multiple_merge_bases_when_task_lca_newer() {
    assert_criss_cross_merge_cli_refuses_multiple_merge_bases(false);
}

#[test]
fn non_ascii_case_only_rename_detection_uses_unicode_case_folding() {
    let seed_repo = |repo_dir: &Path| -> gix::ObjectId {
        init_git_repo(repo_dir, false);
        run_git(repo_dir, &["config", "core.ignoreCase", "true"]);
        let base = commit_files(repo_dir, &[("Éclair.txt", "hello\n")], "base");
        // Build the rename commit (`Éclair.txt` -> `éclair.txt`) via plumbing so
        // `main` stays cleanly checked out with `Éclair.txt` on disk without
        // tripping Git's own ASCII-only `git mv`/`git checkout` checks on
        // Unicode case-folding filesystems such as macOS APFS.
        let repo = gix::open(repo_dir).unwrap();
        let blob_id = repo.write_blob(b"hello\n").unwrap().detach();
        let mut editor = repo
            .edit_tree(gix::ObjectId::empty_tree(repo.object_hash()))
            .unwrap();
        editor
            .upsert("éclair.txt", gix::objs::tree::EntryKind::Blob, blob_id)
            .unwrap();
        let tree_id = editor.write().unwrap().detach();
        let sig = gix::actor::Signature {
            name: "Test".into(),
            email: "test@example.invalid".into(),
            time: gix::date::Time::new(1_700_000_001, 0),
        };
        let commit = gix::objs::Commit {
            tree: tree_id,
            parents: [base].into(),
            author: sig.clone(),
            committer: sig,
            encoding: None,
            message: "unicode-case-rename\n".into(),
            extra_headers: Vec::new(),
        };
        repo.write_object(&commit).unwrap().detach()
    };

    // 1. Clean non-ASCII case-only rename (`Éclair.txt` -> `éclair.txt`).
    //    Only the non-ASCII leading character changes case (`É` U+00C9 -> `é` U+00E9),
    //    so `.to_ascii_lowercase()` would miss `removed_by_lower` on Unicode
    //    case-folding filesystems such as macOS APFS.
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("unicode-case-repo");
        let theirs = seed_repo(&repo_dir);

        // On case-sensitive filesystems, simulate a case-insensitive filesystem
        // alias by hard-linking `Éclair.txt` -> `éclair.txt` (shared `(dev, ino)`)
        // so the `removed_by_lower` Unicode lookup is exercised on every platform.
        if !repo_dir.join("éclair.txt").exists() {
            fs::hard_link(repo_dir.join("Éclair.txt"), repo_dir.join("éclair.txt")).unwrap();
        }

        let opened = open_default(&repo_dir);
        merge_clean_into_index(&opened, theirs).unwrap();
        let idx = opened.repo.open_index().unwrap();
        assert!(idx.entry_by_path("éclair.txt".into()).is_some());
        assert!(idx.entry_by_path("Éclair.txt".into()).is_none());
        assert_eq!(
            fs::read_to_string(repo_dir.join("éclair.txt")).unwrap(),
            "hello\n"
        );
        let dir_names: Vec<String> = fs::read_dir(&repo_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            dir_names
                .iter()
                .any(|n| n == "éclair.txt" || n == "e\u{0301}clair.txt"),
            "expected renamed on-disk entry, got: {dir_names:?}"
        );
        assert!(
            !dir_names
                .iter()
                .any(|n| n == "Éclair.txt" || n == "E\u{0301}clair.txt"),
            "old casing should be removed from disk, got: {dir_names:?}"
        );

        // Also verify `sparse_checkout_trees` in reverse (`éclair.txt` -> `Éclair.txt`).
        let base_tree = opened
            .repo
            .head_commit()
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        let theirs_tree = opened
            .repo
            .find_commit(theirs)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        if !repo_dir.join("Éclair.txt").exists() {
            fs::hard_link(repo_dir.join("éclair.txt"), repo_dir.join("Éclair.txt")).unwrap();
        }
        sparse_checkout_trees(&opened, theirs_tree, base_tree).unwrap();
        let idx = opened.repo.open_index().unwrap();
        assert!(idx.entry_by_path("Éclair.txt".into()).is_some());
        assert!(idx.entry_by_path("éclair.txt".into()).is_none());
        assert_eq!(
            fs::read_to_string(repo_dir.join("Éclair.txt")).unwrap(),
            "hello\n"
        );
    }

    // 2. Dirty non-ASCII source file (`Éclair.txt` modified on disk) must still
    //    fail with `SparseMergeError::DirtyWorktree`.
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("unicode-case-dirty");
        let theirs = seed_repo(&repo_dir);
        fs::write(repo_dir.join("Éclair.txt"), "dirty\n").unwrap();

        let opened = open_default(&repo_dir);
        let err = merge_clean_into_index(&opened, theirs).unwrap_err();
        assert!(
            matches!(err, SparseMergeError::DirtyWorktree(_)),
            "expected DirtyWorktree for dirty non-ASCII rename source, got: {err:?}"
        );
    }

    // 3. On case-sensitive filesystems, an unrelated untracked `éclair.txt`
    //    (distinct `(dev, ino)` from `Éclair.txt`) must still be rejected as
    //    `SparseMergeError::DirtyWorktree`.
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("unicode-case-distinct-inode");
        let theirs = seed_repo(&repo_dir);

        if !repo_dir.join("éclair.txt").exists() {
            fs::write(repo_dir.join("éclair.txt"), "untracked\n").unwrap();
            let opened = open_default(&repo_dir);
            let err = merge_clean_into_index(&opened, theirs).unwrap_err();
            assert!(
                matches!(err, SparseMergeError::DirtyWorktree(_)),
                "expected DirtyWorktree for distinct-inode untracked file, got: {err:?}"
            );
        }
    }
}

struct SubmodGuardFixture {
    repo_dir: PathBuf,
    env: DiscoveryEnv,
    opened: OpenedRepository,
    base_commit_id: gix::ObjectId,
    base_tree: gix::ObjectId,
}

fn init_submod_guard_fixture(tmp: &TempDir) -> SubmodGuardFixture {
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    fs::write(repo_dir.join("untouched.txt"), "keep-me\n").unwrap();
    fs::write(repo_dir.join("changed.txt"), "v1\n").unwrap();
    run_git(&repo_dir, &["add", "untouched.txt", "changed.txt"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let (base_commit_id, base_tree) = {
        let base_commit = opened.repo.head_commit().unwrap();
        (base_commit.id, base_commit.tree_id().unwrap().detach())
    };
    SubmodGuardFixture {
        repo_dir,
        env,
        opened,
        base_commit_id,
        base_tree,
    }
}

fn write_test_commit(
    opened: &OpenedRepository,
    tree: gix::ObjectId,
    parent: gix::ObjectId,
    time_secs: i64,
    message: &str,
) -> gix::ObjectId {
    opened
        .repo
        .write_object(gix::objs::Commit {
            tree,
            parents: vec![parent].into(),
            author: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(time_secs, 0),
            },
            committer: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(time_secs, 0),
            },
            encoding: None,
            message: message.into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach()
}

#[test]
fn sparse_checkout_materializes_submodule_preserves_untouched_stat_and_guards_removal() {
    let tmp = TempDir::new().unwrap();
    let fx = init_submod_guard_fixture(&tmp);

    // Capture the real on-disk Stat for untouched.txt before checkout.
    let before_index = fx.opened.repo.open_index().unwrap();
    let before_stat = before_index
        .entry_by_path("untouched.txt".into())
        .expect("untouched entry")
        .stat;
    assert_ne!(before_stat, gix::index::entry::Stat::default());

    // Target tree with untouched.txt, updated changed.txt, and a submodule
    // (Mode::COMMIT pointing to an OID NOT in this ODB).
    let fake_submod_oid =
        gix::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
    let v2_blob = fx.opened.repo.write_blob(b"v2\n").unwrap().detach();
    let mut editor = fx.opened.repo.edit_tree(fx.base_tree).unwrap();
    editor
        .upsert("changed.txt", EntryKind::Blob, v2_blob)
        .unwrap();
    editor
        .upsert("libs/submod", EntryKind::Commit, fake_submod_oid)
        .unwrap();
    let submod_tree = editor.write().unwrap().detach();

    sparse_checkout_trees(&fx.opened, fx.base_tree, submod_tree).unwrap();
    assert!(fx.repo_dir.join("libs/submod").is_dir());
    assert_eq!(
        fs::read_to_string(fx.repo_dir.join("changed.txt")).unwrap(),
        "v2\n"
    );
    let after_index = fx.opened.repo.open_index().unwrap();
    let after_stat = after_index
        .entry_by_path("untouched.txt".into())
        .expect("untouched entry")
        .stat;
    assert_eq!(
        after_stat, before_stat,
        "untouched entry Stat metadata must be preserved across apply_sparse_plan"
    );

    // Non-empty submodule directory blocks removal; empty submodule directory removes cleanly.
    fs::write(fx.repo_dir.join("libs/submod/local.txt"), "dirty\n").unwrap();
    let dirty_err = sparse_checkout_trees(&fx.opened, submod_tree, fx.base_tree).unwrap_err();
    assert!(
        dirty_err.to_string().contains("non-empty submodule"),
        "expected non-empty submodule refusal, got: {dirty_err}"
    );
    fs::remove_file(fx.repo_dir.join("libs/submod/local.txt")).unwrap();
    sparse_checkout_trees(&fx.opened, submod_tree, fx.base_tree).unwrap();
    assert!(!fx.repo_dir.join("libs/submod").exists());
}

#[test]
fn sparse_checkout_and_worktree_reject_case_variant_dot_git_tree_entries() {
    let tmp = TempDir::new().unwrap();
    let fx = init_submod_guard_fixture(&tmp);

    let evil_blob = fx.opened.repo.write_blob(b"evil\n").unwrap().detach();
    let inner_tree = gix::objs::Tree {
        entries: vec![TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: "config".into(),
            oid: evil_blob,
        }],
    };
    let mut raw_inner = Vec::new();
    gix::objs::WriteTo::write_to(&inner_tree, &mut raw_inner).unwrap();
    let inner_tree_id =
        ObjWrite::write_buf(&fx.opened.repo, gix::objs::Kind::Tree, &raw_inner).unwrap();
    let dotgit_tree = gix::objs::Tree {
        entries: vec![TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: ".GIT".into(),
            oid: inner_tree_id,
        }],
    };
    let mut raw_dotgit = Vec::new();
    gix::objs::WriteTo::write_to(&dotgit_tree, &mut raw_dotgit).unwrap();
    let dotgit_tree_id =
        ObjWrite::write_buf(&fx.opened.repo, gix::objs::Kind::Tree, &raw_dotgit).unwrap();
    let dotgit_commit = write_test_commit(
        &fx.opened,
        dotgit_tree_id,
        fx.base_commit_id,
        1_700_000_400,
        "dotgit\n",
    );

    let checkout_dotgit_err =
        sparse_checkout_trees(&fx.opened, fx.base_tree, dotgit_tree_id).unwrap_err();
    assert!(
        !checkout_dotgit_err.to_string().is_empty(),
        "expected .GIT/config checkout to fail closed"
    );

    let committer = ActorSignature {
        name: "Tester".to_string(),
        email: "tester@example.invalid".to_string(),
        unix_seconds: 1_700_000_200,
        offset_minutes: 0,
    };
    let wt_dotgit = tmp.path().join("wt-dotgit");
    let wt_dotgit_err = add_detached_worktree_with_committer(
        &fx.opened,
        &fx.env,
        "wt-dotgit",
        &wt_dotgit,
        dotgit_commit,
        &committer,
        None,
    )
    .unwrap_err();
    assert!(
        !wt_dotgit_err.is_empty(),
        "expected .GIT/config worktree add to fail closed"
    );
    assert!(!wt_dotgit.exists());
}

#[test]
fn merge_would_keep_tree_preflights_checked_out_worktree_gitattributes() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(&repo_dir, &[("sub/file.txt", "base\n")], "base");

    run_git(&repo_dir, &["checkout", "-b", "topic"]);
    commit_files(&repo_dir, &[("sub/file.txt", "topic\n")], "topic change");
    let topic_oid =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    run_git(&repo_dir, &["checkout", "main"]);
    commit_files(
        &repo_dir,
        &[("sub/file.txt", "topic\n"), ("other.txt", "main\n")],
        "squash on main",
    );
    let main_oid =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    let opened = open_default(&repo_dir);
    let env = clean_env_minimal();

    // FIFO `.gitattributes` in changed ancestor fails closed in checked-out mode
    // without blocking, while unchecked-out mode ignores worktree files.
    let sub_attrs = repo_dir.join("sub/.gitattributes");
    make_fifo(&sub_attrs);
    let fifo_err =
        merge_would_keep_tree(&opened, &env, topic_oid, main_oid, "refs/heads/main", true)
            .unwrap_err();
    assert!(
        fifo_err.contains("non-regular") && fifo_err.contains(".gitattributes"),
        "got: {fifo_err}"
    );
    assert!(
        merge_would_keep_tree(&opened, &env, topic_oid, main_oid, "refs/heads/main", false)
            .unwrap()
    );
    fs::remove_file(&sub_attrs).unwrap();

    // Oversized `.gitattributes` also fails closed in checked-out mode.
    fs::File::create(&sub_attrs)
        .unwrap()
        .set_len(MAX_CONFIG_BYTES + 1)
        .unwrap();
    let big_err =
        merge_would_keep_tree(&opened, &env, topic_oid, main_oid, "refs/heads/main", true)
            .unwrap_err();
    assert!(
        big_err.contains("oversized") && big_err.contains(".gitattributes"),
        "got: {big_err}"
    );
    fs::remove_file(&sub_attrs).unwrap();
}

#[test]
fn sparse_merge_and_checkout_consume_preflighted_info_attributes_without_reread() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let env = clean_env_minimal();

    // Base commit: root `.gitattributes` sets `merge=text eol=lf` on `notes.txt`.
    commit_files(
        &repo_dir,
        &[
            (".gitattributes", "notes.txt merge=text text eol=lf\n"),
            ("notes.txt", "base\n"),
        ],
        "base",
    );

    // Their branch edits `notes.txt`.
    run_git(&repo_dir, &["checkout", "-b", "feature"]);
    commit_files(&repo_dir, &[("notes.txt", "theirs\n")], "theirs");
    let their_commit =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    // Main branch edits the same line of `notes.txt` (would conflict under `merge=text`).
    run_git(&repo_dir, &["checkout", "main"]);
    commit_files(&repo_dir, &[("notes.txt", "ours\n")], "ours");

    // `<commondir>/info/attributes` overrides root `.gitattributes` to `merge=union text eol=crlf`.
    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    let info_attributes = info_dir.join("attributes");
    fs::write(&info_attributes, "notes.txt merge=union text eol=crlf\n").unwrap();

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // Replace `info/attributes` with a FIFO AFTER open; both 3-way merge and
    // worktree checkout must consume the preflighted bytes without touching disk.
    fs::remove_file(&info_attributes).unwrap();
    make_fifo(&info_attributes);

    let merged_tree = merge_clean_into_index(&opened, their_commit)
        .expect("merge_clean_into_index must consume preflighted info/attributes");
    let checked_out = fs::read(repo_dir.join("notes.txt")).unwrap();
    assert_eq!(
        checked_out, b"ours\r\ntheirs\r\n",
        "info/attributes must override root .gitattributes for both merge=union and eol=crlf"
    );

    // Sparse checkout transition also consumes preflighted `info/attributes` without rereading.
    let base_tree = opened
        .repo
        .find_commit(
            gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
                .unwrap(),
        )
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    sparse_checkout_trees(&opened, merged_tree, base_tree)
        .expect("sparse_checkout_trees must consume preflighted info/attributes");
    assert_eq!(
        fs::read(repo_dir.join("notes.txt")).unwrap(),
        b"ours\r\n",
        "sparse_checkout_trees must honor preflighted info/attributes eol=crlf"
    );
}

#[test]
fn merge_would_keep_tree_consumes_preflighted_info_attributes_without_reread() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let env = clean_env_minimal();

    commit_files(&repo_dir, &[("a.txt", "base\n")], "base");
    run_git(&repo_dir, &["checkout", "-b", "topic"]);
    commit_files(&repo_dir, &[("a.txt", "same\n")], "topic change");
    let src = gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
        .unwrap();
    run_git(&repo_dir, &["checkout", "main"]);
    commit_files(&repo_dir, &[("a.txt", "same\n")], "main identical change");
    let dst = gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
        .unwrap();

    // 1. Unsupported `merge=union` in `info/attributes` is still caught after
    //    `info/attributes` is replaced with a FIFO post-open.
    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    let info_attributes = info_dir.join("attributes");
    fs::write(&info_attributes, "a.txt merge=union\n").unwrap();

    let opened_reject = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    fs::remove_file(&info_attributes).unwrap();
    make_fifo(&info_attributes);

    let err =
        merge_would_keep_tree(&opened_reject, &env, src, dst, "refs/heads/main", true).unwrap_err();
    assert!(
        err.contains("unsupported cleanup merge attribute"),
        "expected unsupported cleanup merge attribute from preflighted info/attributes, got: {err}"
    );

    // 2. Benign `eol=crlf` in `info/attributes` swapped to a FIFO post-open
    //    still produces `Ok(true)` without hanging.
    fs::remove_file(&info_attributes).unwrap();
    fs::write(&info_attributes, "a.txt text eol=crlf\n").unwrap();
    let opened_ok = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    fs::remove_file(&info_attributes).unwrap();
    make_fifo(&info_attributes);

    assert!(
        merge_would_keep_tree(&opened_ok, &env, src, dst, "refs/heads/main", true)
            .expect("merge_would_keep_tree must not reread swapped info/attributes")
    );
}

#[test]
fn sparse_merge_and_checkout_honor_info_attributes_over_conflicting_nested_gitattributes() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let env = clean_env_minimal();

    // Base commit: nested `sub/.gitattributes` sets `merge=text text eol=lf`.
    commit_files(
        &repo_dir,
        &[
            ("sub/.gitattributes", "*.txt merge=text text eol=lf\n"),
            ("sub/notes.txt", "base\n"),
        ],
        "base",
    );

    // Feature branch edits `sub/notes.txt`.
    run_git(&repo_dir, &["checkout", "-b", "feature"]);
    commit_files(&repo_dir, &[("sub/notes.txt", "theirs\n")], "theirs");
    let their_commit =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    // Main branch edits the same line (would conflict under nested `merge=text`).
    run_git(&repo_dir, &["checkout", "main"]);
    commit_files(&repo_dir, &[("sub/notes.txt", "ours\n")], "ours");

    // `<commondir>/info/attributes` defines a macro and overrides nested `sub/.gitattributes`
    // to `merge=union text eol=crlf`.
    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    let info_attributes = info_dir.join("attributes");
    fs::write(
        &info_attributes,
        "[attr]unify merge=union text eol=crlf\nsub/*.txt unify\n",
    )
    .unwrap();

    // Cross-check against `git check-attr`.
    let check_attr = run_git(
        &repo_dir,
        &["check-attr", "merge", "text", "eol", "--", "sub/notes.txt"],
    );
    assert!(
        check_attr.contains("merge: union")
            && check_attr.contains("text: set")
            && check_attr.contains("eol: crlf"),
        "expected git check-attr to give info/attributes precedence over sub/.gitattributes: {check_attr}"
    );

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // Swap `info/attributes` to a FIFO after open to prove zero second pathname read.
    fs::remove_file(&info_attributes).unwrap();
    make_fifo(&info_attributes);

    let merged_tree = merge_clean_into_index(&opened, their_commit)
        .expect("merge_clean_into_index must honor info/attributes merge=union over nested rule");
    assert_eq!(
        fs::read(repo_dir.join("sub/notes.txt")).unwrap(),
        b"ours\r\ntheirs\r\n",
        "info/attributes must override nested sub/.gitattributes for both merge=union and eol=crlf"
    );

    let base_tree = opened
        .repo
        .find_commit(
            gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
                .unwrap(),
        )
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    sparse_checkout_trees(&opened, merged_tree, base_tree)
        .expect("sparse_checkout_trees must honor info/attributes over nested sub/.gitattributes");
    assert_eq!(
        fs::read(repo_dir.join("sub/notes.txt")).unwrap(),
        b"ours\r\n",
        "sparse_checkout_trees must honor preflighted info/attributes eol=crlf over nested eol=lf"
    );
}

#[test]
fn sparse_merge_refuses_external_merge_driver_assigned_by_info_attributes_over_nested_rule() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let env = clean_env_minimal();

    commit_files(
        &repo_dir,
        &[
            ("sub/.gitattributes", "*.txt merge=union\n"),
            ("sub/notes.txt", "base\n"),
        ],
        "base",
    );
    run_git(&repo_dir, &["checkout", "-b", "feature"]);
    commit_files(&repo_dir, &[("sub/notes.txt", "theirs\n")], "theirs");
    let their_commit =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    run_git(&repo_dir, &["checkout", "main"]);
    commit_files(&repo_dir, &[("sub/notes.txt", "ours\n")], "ours");

    let mut cfg = fs::read_to_string(repo_dir.join(".git/config")).unwrap();
    cfg.push_str("\n[merge \"ext\"]\n\tdriver = true\n");
    fs::write(repo_dir.join(".git/config"), cfg).unwrap();

    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    let info_attributes = info_dir.join("attributes");
    fs::write(&info_attributes, "sub/*.txt merge=ext\n").unwrap();

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    fs::remove_file(&info_attributes).unwrap();
    make_fifo(&info_attributes);

    let err = merge_clean_into_index(&opened, their_commit).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::ExternalMergeDriver { ref driver, .. } if driver == "ext"),
        "expected external merge driver refusal when info/attributes overrides nested rule, got: {err:?}"
    );
}
