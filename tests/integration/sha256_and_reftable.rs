use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::fixtures::{
    clean_env, generate_ssh_ed25519_keypair, git_cmd, invoke_cli, run_git, run_git_stdin,
    test_sig_env,
};
use tasks::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::inspect::{reference_exact, status_and_index_audit};
use tasks::store::TaskStore;
use tasks::transactions::{
    RefTransaction, extract_commit_signature, validate_index_format_bytes,
    validate_index_format_file,
};
use tasks::worktrees::ActorSignature;
use tempfile::TempDir;

fn init_sha256_tasks_repo(tmp: &TempDir) -> PathBuf {
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "--object-format=sha256", "-b", "main"]);
    fs::write(repo_dir.join("README.md"), "# SHA-256 Demo\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "initial sha256 commit"]);

    let head_hex = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    assert_eq!(
        head_hex.trim().len(),
        64,
        "expected 64-char SHA-256 OID, got: {head_hex}"
    );

    // Bootstrap orphan `refs/heads/tasks` and run `tasks init` CLI.
    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    assert_eq!(opened.repo.object_hash(), gix::hash::Kind::Sha256);
    TaskStore::init(&opened, &env, "SHA", None, &test_sig_env(), false).unwrap();
    drop(opened);

    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["init"]);
    assert_eq!(code, 0, "init failed: {err}");
    assert!(out.contains("tasks"), "got: {out}");
    repo_dir
}

fn assert_git_fsck_clean(repo_dir: &Path) {
    let fsck = run_git(repo_dir, &["fsck", "--full", "--strict"]);
    assert!(
        !fsck.contains("error") && !fsck.contains("missing"),
        "git fsck reported issues: {fsck}"
    );
}

#[test]
fn sha256_task_lifecycle_create_edit_comment_archive_and_check() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_sha256_tasks_repo(&tmp);

    // `create`
    let (code, out, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &["create", "First SHA-256 task", "--body", "Initial body."],
    );
    assert_eq!(code, 0, "create 1 failed: {err}");
    assert!(out.contains("SHA-1 First SHA-256 task.md"), "got: {out}");

    let (code, _, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &["create", "Second SHA-256 task", "--body", "Second body."],
    );
    assert_eq!(code, 0, "create 2 failed: {err}");

    // `list` (text + JSON) & `show`
    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["list"]);
    assert_eq!(code, 0, "list failed: {err}");
    assert!(
        out.contains("SHA-1\topen\tFirst SHA-256 task"),
        "got: {out}"
    );
    assert!(
        out.contains("SHA-2\topen\tSecond SHA-256 task"),
        "got: {out}"
    );

    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["list", "--json"]);
    assert_eq!(code, 0, "list --json failed: {err}");
    let listed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 2);

    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["show", "1"]);
    assert_eq!(code, 0, "show failed: {err}");
    assert!(
        out.contains("# SHA-1: First SHA-256 task") && out.contains("Initial body."),
        "got: {out}"
    );

    // `edit`
    let (code, _, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &[
            "edit",
            "1",
            "--title",
            "Renamed SHA-256 task",
            "--body",
            "Updated body.",
        ],
    );
    assert_eq!(code, 0, "edit failed: {err}");
    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["show", "1"]);
    assert_eq!(code, 0, "show after edit failed: {err}");
    assert!(
        out.contains("# SHA-1: Renamed SHA-256 task") && out.contains("Updated body."),
        "got: {out}"
    );

    // `comment`
    let (code, _, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &["comment", "1", "--body", "Verified on SHA-256."],
    );
    assert_eq!(code, 0, "comment failed: {err}");
    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["show", "1"]);
    assert_eq!(code, 0, "show after comment failed: {err}");
    assert!(out.contains("Verified on SHA-256."), "got: {out}");

    // `status` (plain + JSON)
    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["status"]);
    assert_eq!(code, 0, "status failed: {err}");
    assert!(
        out.contains("No active") || out.contains("SHA-"),
        "got: {out}"
    );
    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["status", "--json"]);
    assert_eq!(code, 0, "status --json failed: {err}");
    let _: serde_json::Value = serde_json::from_str(&out).unwrap();

    // `close`
    let (code, _, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &["close", "2", "--body", "Closed on SHA-256."],
    );
    assert_eq!(code, 0, "close failed: {err}");
    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["show", "2"]);
    assert_eq!(code, 0, "show 2 failed: {err}");
    assert!(out.contains("Status: closed"), "got: {out}");

    // `archive` & `unarchive`
    let (code, _, err) = invoke_cli(&repo_dir, tmp.path(), &["archive", "1"]);
    assert_eq!(code, 0, "archive failed: {err}");
    let (code, out, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &["list", "all", "--include-archived"],
    );
    assert_eq!(code, 0, "list archived failed: {err}");
    assert!(
        out.contains("Renamed SHA-256 task (archived)"),
        "got: {out}"
    );

    let (code, _, err) = invoke_cli(&repo_dir, tmp.path(), &["unarchive", "1"]);
    assert_eq!(code, 0, "unarchive failed: {err}");

    // `check`
    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["check"]);
    assert_eq!(code, 0, "check failed: {err}");
    assert_eq!(out.trim(), "Checked 2 task(s): OK");

    assert_git_fsck_clean(&repo_dir);
}

#[test]
fn sha256_three_way_merge_creates_two_parent_commit_and_removes_worktree() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_sha256_tasks_repo(&tmp);

    let (code, _, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &["create", "Renamed SHA-256 task", "--body", "Merge body."],
    );
    assert_eq!(code, 0, "create 1 failed: {err}");

    // `merge` (three-way non-FF merge: advance `main` AND modify a separate file on `task/sha-1`)
    run_git(&repo_dir, &["branch", "task/sha-1", "main"]);
    let wt1 = tmp.path().join("wt-sha-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt1.to_str().unwrap(), "task/sha-1"],
    );
    fs::write(wt1.join("sha256_feature.rs"), "pub fn sha256_ok() {}\n").unwrap();
    run_git(&wt1, &["add", "sha256_feature.rs"]);
    run_git(&wt1, &["commit", "-m", "add sha256 feature"]);

    // Advance `main` with a disjoint file so `tasks merge` exercises 3-way in-memory merge + merge commit creation.
    fs::write(repo_dir.join("main_side.txt"), "main progress\n").unwrap();
    run_git(&repo_dir, &["add", "main_side.txt"]);
    run_git(&repo_dir, &["commit", "-m", "advance main"]);

    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["merge", "1"]);
    assert_eq!(code, 0, "merge failed: {err}");
    assert!(
        out.contains("SHA-1 (Renamed SHA-256 task) merged into local main."),
        "got: {out}"
    );
    assert!(repo_dir.join("sha256_feature.rs").exists());
    assert!(repo_dir.join("main_side.txt").exists());
    assert!(!wt1.exists(), "clean task worktree should be removed");

    // Verify merge commit has 2 parents (both 64-char SHA-256 OIDs).
    let parents = run_git(&repo_dir, &["rev-list", "--parents", "-n", "1", "main"]);
    let parent_oids: Vec<&str> = parents.split_whitespace().collect();
    assert_eq!(parent_oids.len(), 3, "expected merge commit with 2 parents");
    for oid in &parent_oids {
        assert_eq!(oid.len(), 64, "expected SHA-256 OID, got: {oid}");
    }

    assert_git_fsck_clean(&repo_dir);
}

#[test]
fn sha256_cleanup_removes_merged_and_squash_integrated_branches() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_sha256_tasks_repo(&tmp);

    let (code, _, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &["create", "Merged SHA-256 task", "--body", "Body 1."],
    );
    assert_eq!(code, 0, "create 1 failed: {err}");
    let (code, _, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &["create", "Squashed SHA-256 task", "--body", "Body 2."],
    );
    assert_eq!(code, 0, "create 2 failed: {err}");

    // Task 1: merged directly into `main`.
    run_git(&repo_dir, &["branch", "task/sha-1", "main"]);
    let wt1 = tmp.path().join("wt-sha-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt1.to_str().unwrap(), "task/sha-1"],
    );
    fs::write(wt1.join("sha256_feature.rs"), "pub fn sha256_ok() {}\n").unwrap();
    run_git(&wt1, &["add", "sha256_feature.rs"]);
    run_git(&wt1, &["commit", "-m", "add sha256 feature"]);
    let (code, _, err) = invoke_cli(&repo_dir, tmp.path(), &["merge", "1"]);
    assert_eq!(code, 0, "merge 1 failed: {err}");

    // Task 2: squash-merged into `main` so `tasks cleanup` exercises in-memory
    // 3-way `merge_would_keep_tree` on SHA-256.
    run_git(&repo_dir, &["branch", "task/sha-2", "main"]);
    let wt2 = tmp.path().join("wt-sha-2");
    run_git(
        &repo_dir,
        &["worktree", "add", wt2.to_str().unwrap(), "task/sha-2"],
    );
    fs::write(wt2.join("squashed.txt"), "same content\n").unwrap();
    run_git(&wt2, &["add", "squashed.txt"]);
    run_git(&wt2, &["commit", "-m", "branch change"]);

    fs::write(repo_dir.join("squashed.txt"), "same content\n").unwrap();
    run_git(&repo_dir, &["add", "squashed.txt"]);
    run_git(&repo_dir, &["commit", "-m", "squash onto main"]);

    let (code, _, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &["close", "2", "--body", "Squashed onto main."],
    );
    assert_eq!(code, 0, "close failed: {err}");

    // `cleanup` preview and `--apply` remove both `task/sha-1` and squash-integrated `task/sha-2`.
    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["cleanup"]);
    assert_eq!(code, 0, "cleanup preview failed: {err}");
    assert!(
        out.contains("Would remove branch task/sha-1"),
        "expected task/sha-1 in cleanup preview: {out}"
    );
    assert!(
        out.contains("Would remove ")
            && out.contains("wt-sha-2")
            && out.contains("Would remove branch task/sha-2"),
        "expected squash-integrated task/sha-2 in cleanup preview: {out}"
    );

    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["cleanup", "--apply"]);
    assert_eq!(code, 0, "cleanup --apply failed: {err}");
    assert!(out.contains("Removed branch task/sha-1"), "got: {out}");
    assert!(out.contains("Removed branch task/sha-2"), "got: {out}");
    assert!(!wt2.exists());

    assert_git_fsck_clean(&repo_dir);
}

#[test]
fn sha256_index_v2_v4_split_sparse_and_packed_refs() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "--object-format=sha256", "-b", "main"]);
    // Multiple files with varied path lengths to exercise 8-byte padding with 32-byte OIDs!
    for (rel, body) in [
        ("a", "1\n"),
        ("ab", "2\n"),
        ("abc", "3\n"),
        ("abcd", "4\n"),
        ("abcde", "5\n"),
        ("abcdef", "6\n"),
        ("abcdefg", "7\n"),
        ("abcdefgh", "8\n"),
        ("nested/dir/file.txt", "nested\n"),
    ] {
        let p = repo_dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, body).unwrap();
    }
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "multi-entry sha256"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    assert_eq!(opened.repo.object_hash(), gix::hash::Kind::Sha256);

    // 1. v2 index validates under Sha256 and fails under Sha1!
    let v2_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v2_bytes, gix::hash::Kind::Sha256).unwrap();
    assert!(validate_index_format_bytes(&v2_bytes, gix::hash::Kind::Sha1).is_err());

    // 2. v4 index validates under Sha256!
    run_git(&repo_dir, &["update-index", "--index-version", "4"]);
    let v4_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v4_bytes, gix::hash::Kind::Sha256).unwrap();
    validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash()).unwrap();

    // 3. Packed SHA-256 refs work for exact lookup, CAS transactions, and case mismatch rejection!
    run_git(&repo_dir, &["pack-refs", "--all"]);
    assert!(
        !repo_dir.join(".git/refs/heads/main").exists(),
        "main ref should be packed"
    );
    let main_ref = reference_exact(&opened, "refs/heads/main").unwrap();
    let main_oid = main_ref.id.expect("direct packed ref");
    assert_eq!(main_oid.kind(), gix::hash::Kind::Sha256);
    assert!(
        reference_exact(&opened, "refs/heads/Main").is_err(),
        "case-mismatched packed ref must fail"
    );

    let mut expected = BTreeMap::new();
    expected.insert("refs/heads/main".to_string(), Some(main_oid));
    expected.insert("refs/heads/sha256-created".to_string(), None);
    let tx = RefTransaction::prepare(
        &opened,
        Some("refs/heads/sha256-created"),
        Some(main_oid),
        &expected,
        Some(ActorSignature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            unix_seconds: 1_700_000_000,
            offset_minutes: 0,
        }),
        "create sha256 ref from packed guard",
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        reference_exact(&opened, "refs/heads/sha256-created")
            .unwrap()
            .id,
        Some(main_oid)
    );

    // 4. Split index in a SHA-256 repo is rejected fail-closed!
    run_git(&repo_dir, &["update-index", "--split-index"]);
    let split_err =
        validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())
            .unwrap_err();
    assert!(
        split_err.contains("split Git index"),
        "expected split index refusal on sha256, got: {split_err}"
    );
    let status_err = status_and_index_audit(&opened, false, None).unwrap_err();
    assert!(status_err.contains("split Git index"), "got: {status_err}");

    // 5. Sparse index in a SHA-256 repo is rejected fail-closed!
    let sparse_dir = tmp.path().join("sparse-sha256");
    fs::create_dir(&sparse_dir).unwrap();
    run_git(
        &sparse_dir,
        &["init", "--object-format=sha256", "-b", "main"],
    );
    fs::create_dir_all(sparse_dir.join("dir_a")).unwrap();
    fs::create_dir_all(sparse_dir.join("dir_b")).unwrap();
    fs::write(sparse_dir.join("dir_a/a.txt"), "a\n").unwrap();
    fs::write(sparse_dir.join("dir_b/b.txt"), "b\n").unwrap();
    run_git(&sparse_dir, &["add", "."]);
    run_git(&sparse_dir, &["commit", "-m", "init"]);
    run_git(
        &sparse_dir,
        &["sparse-checkout", "init", "--cone", "--sparse-index"],
    );
    run_git(&sparse_dir, &["sparse-checkout", "set", "dir_a"]);
    let opened_sparse = open_fail_closed(&sparse_dir, &env, &OpenHooks::default()).unwrap();
    let sparse_err = validate_index_format_file(
        &opened_sparse.repo.index_path(),
        opened_sparse.repo.object_hash(),
    )
    .unwrap_err();
    assert!(
        sparse_err.contains("sparse Git index"),
        "expected sparse index refusal on sha256, got: {sparse_err}"
    );
}

#[test]
fn sha256_signed_commits_gpgsig_sha256_and_merge_verification() {
    let tmp = TempDir::new().unwrap();
    let (_key_path, pub_key_path, pub_key) = generate_ssh_ed25519_keypair(tmp.path());
    let allowed_path = tmp.path().join("allowed_signers");
    fs::write(&allowed_path, format!("tester@example.invalid {pub_key}")).unwrap();

    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "--object-format=sha256", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    run_git(&repo_dir, &["config", "gpg.format", "ssh"]);
    run_git(
        &repo_dir,
        &["config", "user.signingkey", pub_key_path.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &[
            "config",
            "gpg.ssh.allowedSignersFile",
            allowed_path.to_str().unwrap(),
        ],
    );
    run_git(&repo_dir, &["config", "commit.gpgsign", "true"]);
    run_git(&repo_dir, &["config", "merge.verifySignatures", "true"]);

    fs::write(repo_dir.join("base.txt"), "base\n").unwrap();
    run_git(&repo_dir, &["add", "base.txt"]);
    run_git(&repo_dir, &["commit", "-S", "-m", "initial signed"]);

    // Initialize tasks branch with signed commit -> must write `gpgsig-sha256` and pass `git verify-commit`!
    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, "SIG", None, &test_sig_env(), true).unwrap();

    let tasks_raw = run_git(&repo_dir, &["cat-file", "commit", "refs/heads/tasks"]);
    assert!(
        tasks_raw.contains("\ngpgsig-sha256 -----BEGIN SSH SIGNATURE-----"),
        "expected gpgsig-sha256 header on SHA-256 tasks commit, got:\n{tasks_raw}"
    );
    assert!(
        !tasks_raw.contains("\ngpgsig "),
        "SHA-256 commit must not use SHA-1 gpgsig header"
    );
    run_git(&repo_dir, &["verify-commit", "refs/heads/tasks"]);

    // Create task & signed branch commit, then run `tasks merge` with `merge.verifySignatures = true`!
    let (code, _, err) = invoke_cli(
        &repo_dir,
        tmp.path(),
        &[
            "create",
            "Signed SHA-256 merge",
            "--body",
            "Verify signing.",
        ],
    );
    assert_eq!(code, 0, "create failed: {err}");
    run_git(&repo_dir, &["verify-commit", "refs/heads/tasks"]);

    run_git(&repo_dir, &["branch", "task/sig-1", "main"]);
    let wt_dir = tmp.path().join("wt-sig-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_dir.to_str().unwrap(), "task/sig-1"],
    );
    fs::write(wt_dir.join("signed_feature.txt"), "verified\n").unwrap();
    run_git(&wt_dir, &["add", "signed_feature.txt"]);
    run_git(&wt_dir, &["commit", "-S", "-m", "signed sha256 feature"]);

    // Advance main with another signed commit to force a signed 3-way merge commit.
    fs::write(repo_dir.join("other.txt"), "other\n").unwrap();
    run_git(&repo_dir, &["add", "other.txt"]);
    run_git(&repo_dir, &["commit", "-S", "-m", "advance main signed"]);

    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["merge", "1"]);
    assert_eq!(code, 0, "signed sha256 merge failed: {err}");
    assert!(
        out.contains("SIG-1 (Signed SHA-256 merge) merged into local main."),
        "got: {out}"
    );

    // Real `git verify-commit` MUST accept the merge commit written by `tasks`!
    run_git(&repo_dir, &["verify-commit", "main"]);
    let merge_raw = run_git(&repo_dir, &["cat-file", "commit", "main"]);
    assert!(
        merge_raw.contains("\ngpgsig-sha256 -----BEGIN SSH SIGNATURE-----"),
        "expected gpgsig-sha256 on merge commit:\n{merge_raw}"
    );

    // A SHA-256 commit carrying only SHA-1 `gpgsig` header must be rejected as unsigned!
    let wrong_hdr = merge_raw.replacen("\ngpgsig-sha256 ", "\ngpgsig ", 1);
    let wrong_hex = run_git_stdin(
        &repo_dir,
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        wrong_hdr.as_bytes(),
    );
    let wrong_oid = gix::ObjectId::from_hex(wrong_hex.trim().as_bytes()).unwrap();
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let err = extract_commit_signature(&opened, wrong_oid).unwrap_err();
    assert!(
        err.contains("not signed"),
        "expected SHA-1 gpgsig header in SHA-256 repo to be rejected as unsigned, got: {err}"
    );
}

fn is_unsupported_reftable_error(exit_code: Option<i32>, stderr: &str) -> bool {
    matches!(exit_code, Some(128 | 129))
        && ((stderr.contains("unknown option") && stderr.contains("ref-format"))
            || (stderr.contains("unknown ref storage format") && stderr.contains("reftable")))
}

#[test]
fn reftable_unsupported_error_classifier_only_matches_missing_reftable_support() {
    assert!(is_unsupported_reftable_error(
        Some(129),
        "error: unknown option `ref-format=reftable'\nusage: git init ...\n"
    ));
    assert!(is_unsupported_reftable_error(
        Some(128),
        "fatal: unknown ref storage format 'reftable'\n"
    ));
    assert!(!is_unsupported_reftable_error(
        Some(128),
        "fatal: cannot mkdir repo: Permission denied\n"
    ));
    assert!(!is_unsupported_reftable_error(
        Some(1),
        "error: unknown option `ref-format=reftable'\n"
    ));
    assert!(!is_unsupported_reftable_error(
        None,
        "fatal: unknown ref storage format 'reftable'\n"
    ));
}

fn assert_reftable_rejected(dir: &Path, tmp_root: &Path, env: &DiscoveryEnv, name: &str) {
    let err = open_fail_closed(dir, env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("unsupported repository reference storage") && err.contains("reftable"),
        "expected fail-closed reftable rejection for {name}, got: {err}"
    );

    for cli_args in [vec!["list"], vec!["status"], vec!["check"], vec!["init"]] {
        let (code, _, stderr) = invoke_cli(dir, tmp_root, &cli_args);
        assert_eq!(code, 1, "expected exit 1 for {:?} on {name}", cli_args);
        assert!(
            stderr.contains("unsupported repository reference storage")
                && stderr.contains("reftable"),
            "expected clear reftable error for {:?} on {name}, got: {stderr}",
            cli_args
        );
    }
}

#[test]
fn reftable_and_unsupported_extensions_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env(tmp.path());

    // 1. Real reftable repositories (both SHA-1 and SHA-256) fail closed cleanly!
    let mut reftable_supported: Option<bool> = None;
    for (name, init_args) in [
        (
            "reftable-sha1",
            vec!["init", "-q", "--ref-format=reftable", "-b", "main"],
        ),
        (
            "reftable-sha256",
            vec![
                "init",
                "-q",
                "--object-format=sha256",
                "--ref-format=reftable",
                "-b",
                "main",
            ],
        ),
    ] {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).unwrap();
        let out = git_cmd(&dir, tmp.path())
            .env("LC_ALL", "C")
            .args(&init_args)
            .output()
            .expect("spawn git");
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if reftable_supported != Some(true)
                && is_unsupported_reftable_error(out.status.code(), &stderr)
            {
                reftable_supported = Some(false);
                eprintln!(
                    "skipping live `git init --ref-format=reftable` check for {name}: host git lacks reftable support ({})",
                    stderr.trim()
                );
                continue;
            }
            panic!(
                "git {init_args:?} failed unexpectedly for {name} ({}):\nstdout: {}\nstderr: {}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                stderr
            );
        }
        reftable_supported = Some(true);
        fs::write(dir.join("README.md"), "reftable\n").unwrap();
        run_git(&dir, &["add", "README.md"]);
        run_git(&dir, &["commit", "-m", "initial"]);

        assert_reftable_rejected(&dir, tmp.path(), &env, name);
    }

    // 2. Unconditional synthesized reftable, unsupported repositoryFormatVersion,
    //    and unknown v1 extensions fail closed regardless of host Git version!
    {
        let dir = tmp.path().join("synthesized-reftable");
        fs::create_dir(&dir).unwrap();
        run_git(&dir, &["init", "-b", "main"]);
        fs::write(
            dir.join(".git/config"),
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\trefStorage = reftable\n",
        )
        .unwrap();
        assert_reftable_rejected(&dir, tmp.path(), &env, "synthesized-reftable");
    }

    for (name, config_text, expected_substr) in [
        (
            "bad-version-2",
            "[core]\n\trepositoryformatversion = 2\n",
            "unsupported repository format version",
        ),
        (
            "compat-object-format",
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n\tcompatobjectformat = sha1\n",
            "unsupported repository extension",
        ),
        (
            "unknown-v1-ext",
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tfutureext = true\n",
            "unsupported repository extension",
        ),
    ] {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).unwrap();
        run_git(&dir, &["init", "-b", "main"]);
        fs::write(dir.join(".git/config"), config_text).unwrap();
        let err = open_fail_closed(&dir, &env, &OpenHooks::default()).unwrap_err();
        assert!(
            err.contains(expected_substr),
            "expected {expected_substr:?} for {name}, got: {err}"
        );
    }
}
