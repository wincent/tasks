use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use crate::fixtures::{
    clean_env, init_basic_repo, init_tasks_repo, init_tasks_repo_with, invoke_cli,
    is_case_insensitive_fs, run_git, run_git_stdin, run_git_with_home,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::reference_exact;
use tasks::state::repo_state_dir;
use tasks::store::{BRANCH, CONFIG_SETUP, TaskStore, verify_history_independence};
use tempfile::TempDir;

fn mktree_bytes(repo: &Path, input: &[u8]) -> String {
    run_git_stdin(repo, &["mktree"], input).trim().to_owned()
}

fn hash_blob(repo: &Path, data: &[u8]) -> String {
    run_git_stdin(repo, &["hash-object", "-w", "--stdin"], data)
        .trim()
        .to_owned()
}

#[test]
fn open_rejects_file_obstructing_tasks_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
    fs::write(repo.join("tasks"), "not a dir\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("task checkout must be a real directory"),
        "file obstruction error: {err}"
    );
}

#[test]
fn open_rejects_symlink_obstructing_tasks_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, repo.join("tasks")).unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("task checkout must be a real directory"),
        "symlink obstruction error: {err}"
    );
}

#[test]
fn open_rejects_unregistered_tasks_directory() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
    fs::create_dir(repo.join("tasks")).unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("expected a registered tasks worktree"),
        "unregistered dir error: {err}"
    );
}

#[test]
fn open_rejects_detached_head_and_wrong_branch_in_tasks_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "VAL");
    let td = repo.join("tasks");
    run_git(&td, &["checkout", "--detach", "HEAD"]);
    let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("must have the committed tasks branch checked out"),
        "detached HEAD error: {err}"
    );

    run_git(&td, &["checkout", "-b", "wrong-branch"]);
    let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("must have the committed tasks branch checked out"),
        "wrong branch error: {err}"
    );
}

#[test]
fn open_rejects_tasks_branch_checked_out_elsewhere() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
    let elsewhere = tmp.path().join("elsewhere");
    run_git(
        &repo,
        &["worktree", "add", elsewhere.to_str().unwrap(), "tasks"],
    );
    let (code, _, err) = invoke_cli(&repo, &home, &["list"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("tasks is checked out at") && err.contains("relocate it to"),
        "checked out elsewhere error: {err}"
    );
}

#[test]
fn open_rejects_symbolic_default_target_branch() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
    run_git(&repo, &["branch", "trunk", "main"]);
    run_git(
        &repo,
        &["symbolic-ref", "refs/heads/main", "refs/heads/trunk"],
    );
    let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("main must be a direct branch to verify task history independence"),
        "symbolic default_target_branch error: {err}"
    );
}

#[test]
fn open_rejects_non_regular_tasks_config() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "VAL", None, false);
    let head_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    let empty_tree = run_git(&repo, &["hash-object", "-t", "tree", "/dev/null"])
        .trim()
        .to_owned();
    let blob = hash_blob(&repo, b"prefix: VAL\n");

    for (label, line) in [
        ("symlink", format!("120000 blob {blob}\t.tasks.yml\n")),
        ("tree", format!("040000 tree {empty_tree}\t.tasks.yml\n")),
        (
            "gitlink",
            format!("160000 commit {head_main}\t.tasks.yml\n"),
        ),
    ] {
        let tree = mktree_bytes(&repo, line.as_bytes());
        let commit = run_git(&repo, &["commit-tree", &tree, "-m", label])
            .trim()
            .to_owned();
        run_git(&repo, &["update-ref", BRANCH, &commit]);
        let (code, _, err) = invoke_cli(&repo, &home, &["check"]);
        assert_eq!(code, 1, "case {label}");
        assert!(
            err.contains(&format!(
                ".tasks.yml on {BRANCH} must be a regular file; {CONFIG_SETUP}"
            )),
            "case {label}: got {err}"
        );
    }
}

#[test]
fn open_rejects_tasks_branch_sharing_history_with_main() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);
    fs::write(repo_dir.join(".tasks.yml"), "prefix: BAD\n").unwrap();
    run_git_with_home(&repo_dir, &home, &["add", ".tasks.yml"]);
    run_git_with_home(&repo_dir, &home, &["commit", "-m", "shared-root"]);
    run_git_with_home(&repo_dir, &home, &["branch", "tasks", "main"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let err = TaskStore::open(&opened, &env).err().unwrap();
    assert!(
        err.contains("orphan"),
        "expected orphan history rejection, got: {err}"
    );
}

#[test]
fn open_and_verify_history_independence_reject_forged_witness_in_symlinked_state_dir() {
    // Non-orphan `refs/heads/tasks` (distinct child commit of `main`, so `tasks_id != target_id`)
    // with a symlinked `<common_dir>/tasks` containing a forged `history-independence` witness
    // must fail closed instead of trusting the external witness file.
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_basic_repo(&tmp);

    // Create `tasks` as a child commit of `main` so `tasks_id != main_id` while sharing ancestry.
    run_git_with_home(&repo_dir, &home, &["checkout", "-b", "tasks"]);
    fs::write(repo_dir.join(".tasks.yml"), "prefix: BAD\n").unwrap();
    run_git_with_home(&repo_dir, &home, &["add", ".tasks.yml"]);
    run_git_with_home(&repo_dir, &home, &["commit", "-m", "shared-tasks-child"]);
    run_git_with_home(&repo_dir, &home, &["checkout", "main"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let main_id = reference_exact(&opened, "refs/heads/main")
        .unwrap()
        .id
        .unwrap();
    let tasks_id = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
    assert_ne!(tasks_id, main_id);

    let outside = tmp.path().join("outside-state");
    fs::create_dir(&outside).unwrap();
    fs::write(
        outside.join("history-independence"),
        format!("v1\n{tasks_id} {main_id}\n"),
    )
    .unwrap();

    let state_dir = repo_state_dir(&opened.common_dir);
    if state_dir.exists() {
        fs::remove_dir_all(&state_dir).unwrap();
    }
    symlink(&outside, &state_dir).unwrap();

    assert_eq!(
        verify_history_independence(&opened, tasks_id, main_id).unwrap_err(),
        "task state must be a real directory"
    );
    assert_eq!(
        TaskStore::open(&opened, &env).err().unwrap(),
        "task state must be a real directory"
    );
    assert_eq!(
        TaskStore::ensure_checkout(&opened, &env).unwrap_err(),
        "task state must be a real directory"
    );
    let (code, out, err) = invoke_cli(&repo_dir, tmp.path(), &["list"]);
    assert_eq!(code, 1, "list stdout={out:?} stderr={err:?}");
    assert!(out.is_empty(), "unexpected stdout: {out:?}");
    assert!(
        err.contains("task state must be a real directory"),
        "expected state dir error from list, got: {err:?}"
    );
}

#[test]
fn open_and_verify_history_independence_validate_state_dir_for_orphan_branch() {
    // Genuine orphan `refs/heads/tasks`: symlink, dangling symlink, and regular file
    // `<common_dir>/tasks` fail closed; absent `<common_dir>/tasks` works read-only without
    // creating the directory; real `<common_dir>/tasks` persists the witness.
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "WIT", None, false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let main_id = reference_exact(&opened, "refs/heads/main")
        .unwrap()
        .id
        .unwrap();
    let tasks_id = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    // Symlinked state dir with crafted witness fails closed.
    let outside = tmp.path().join("outside-orphan-state");
    fs::create_dir(&outside).unwrap();
    fs::write(
        outside.join("history-independence"),
        format!("v1\n{tasks_id} {main_id}\n"),
    )
    .unwrap();
    if state_dir.exists() {
        fs::remove_dir_all(&state_dir).unwrap();
    }
    symlink(&outside, &state_dir).unwrap();
    assert_eq!(
        verify_history_independence(&opened, tasks_id, main_id).unwrap_err(),
        "task state must be a real directory"
    );
    assert_eq!(
        TaskStore::open(&opened, &env).err().unwrap(),
        "task state must be a real directory"
    );

    // Dangling symlink fails closed.
    fs::remove_file(&state_dir).unwrap();
    symlink(tmp.path().join("does-not-exist"), &state_dir).unwrap();
    assert_eq!(
        verify_history_independence(&opened, tasks_id, main_id).unwrap_err(),
        "task state must be a real directory"
    );
    assert_eq!(
        TaskStore::open(&opened, &env).err().unwrap(),
        "task state must be a real directory"
    );

    // Regular file fails closed.
    fs::remove_file(&state_dir).unwrap();
    fs::write(&state_dir, b"not a dir\n").unwrap();
    assert_eq!(
        verify_history_independence(&opened, tasks_id, main_id).unwrap_err(),
        "task state must be a real directory"
    );
    assert_eq!(
        TaskStore::open(&opened, &env).err().unwrap(),
        "task state must be a real directory"
    );

    // Absent state dir succeeds read-only without creating `<common_dir>/tasks`.
    fs::remove_file(&state_dir).unwrap();
    assert!(fs::symlink_metadata(&state_dir).is_err());
    verify_history_independence(&opened, tasks_id, main_id).unwrap();
    TaskStore::open(&opened, &env).unwrap();
    assert!(
        fs::symlink_metadata(&state_dir).is_err(),
        "read-only open/verify must not create absent state dir"
    );

    // Real directory succeeds and persists the witness file.
    fs::create_dir(&state_dir).unwrap();
    TaskStore::open(&opened, &env).unwrap();
    let witness = fs::read_to_string(state_dir.join("history-independence")).unwrap();
    assert!(
        witness
            .lines()
            .any(|line| line == format!("{tasks_id} {main_id}")),
        "expected witness entry in {witness:?}"
    );
}

#[test]
fn open_and_ensure_checkout_reject_nested_tasks_worktree_missing_git_file() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "BST");
    let tasks_wt = repo.join("tasks");
    assert!(tasks_wt.join(".git").is_file());

    // Removing `tasks/.git` leaves the directory and `.git/worktrees/tasks`
    // registration intact; upward discovery from `tasks/` then opens the
    // primary repository instead of the linked worktree admin dir.
    fs::remove_file(tasks_wt.join(".git")).unwrap();

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let open_err = TaskStore::open(&opened, &env)
        .err()
        .expect("TaskStore::open must fail when tasks/.git is missing");
    assert!(
        open_err.contains("inspect invalid worktree")
            && open_err.contains(&tasks_wt.display().to_string())
            && open_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::open, got: {open_err}"
    );

    let ensure_err = TaskStore::ensure_checkout(&opened, &env)
        .expect_err("TaskStore::ensure_checkout must fail when tasks/.git is missing");
    assert!(
        ensure_err.contains("inspect invalid worktree")
            && ensure_err.contains(&tasks_wt.display().to_string())
            && ensure_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::ensure_checkout, got: {ensure_err}"
    );

    // Even if the primary repository HEAD also points at `refs/heads/tasks`,
    // `git_dir` identity verification must still reject the broken `tasks/`
    // checkout rather than silently accepting the primary checkout.
    fs::write(repo.join(".git/HEAD"), format!("ref: {BRANCH}\n")).unwrap();
    let opened_tasks_head = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let open_err = TaskStore::open(&opened_tasks_head, &env)
        .err()
        .expect("TaskStore::open must reject mismatched git_dir even when primary HEAD is tasks");
    assert!(
        open_err.contains("inspect invalid worktree") && open_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::open, got: {open_err}"
    );
    let ensure_err = TaskStore::ensure_checkout(&opened_tasks_head, &env).expect_err(
        "TaskStore::ensure_checkout must reject mismatched git_dir even when primary HEAD is tasks",
    );
    assert!(
        ensure_err.contains("inspect invalid worktree") && ensure_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::ensure_checkout, got: {ensure_err}"
    );
}

#[test]
fn open_and_ensure_checkout_reject_nested_worktree_missing_git_file_when_tasks_absent() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "BST", None, false);
    let tasks_wt = repo.join("tasks");
    assert!(!tasks_wt.exists());

    let broken_wt = repo.join(".agent-worktrees").join("broken-nested");
    fs::create_dir_all(broken_wt.parent().unwrap()).unwrap();
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "--detach",
            broken_wt.to_str().unwrap(),
            "main",
        ],
    );
    fs::remove_file(broken_wt.join(".git")).unwrap();

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let open_err = TaskStore::open(&opened, &env)
        .err()
        .expect("TaskStore::open must fail closed on nested worktree missing .git");
    assert!(
        open_err.contains("inspect invalid worktree")
            && open_err.contains(&broken_wt.display().to_string())
            && open_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::open, got: {open_err}"
    );

    let ensure_err = TaskStore::ensure_checkout(&opened, &env)
        .expect_err("TaskStore::ensure_checkout must fail closed on nested worktree missing .git");
    assert!(
        ensure_err.contains("inspect invalid worktree")
            && ensure_err.contains(&broken_wt.display().to_string())
            && ensure_err.contains("invalid .git link"),
        "expected invalid worktree error from TaskStore::ensure_checkout, got: {ensure_err}"
    );
    assert!(
        !tasks_wt.exists(),
        "ensure_checkout must not create tasks/ when a registered worktree is invalid"
    );
}

#[test]
fn open_and_ensure_checkout_allow_missing_default_target_branch() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "DEF", Some("develop"), false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let store = TaskStore::open(&opened, &env)
        .expect("TaskStore::open must allow missing default_target_branch");
    assert_eq!(store.config.default_target_branch, "develop");
    assert!(!store.checked_out);

    let wt_path = TaskStore::ensure_checkout(&opened, &env)
        .expect("TaskStore::ensure_checkout must allow missing default_target_branch");
    assert!(wt_path.is_dir());

    let store_after = TaskStore::open(&opened, &env)
        .expect("TaskStore::open must succeed after checkout with missing target branch");
    assert!(store_after.checked_out);
}

#[test]
fn open_and_ensure_checkout_reject_corrupt_default_target_ref() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "DEF", Some("develop"), false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let corrupt_ref = opened.common_dir.join("refs/heads/develop");
    fs::write(&corrupt_ref, "not-a-valid-oid\n").unwrap();

    let open_err = TaskStore::open(&opened, &env)
        .err()
        .expect("TaskStore::open must fail closed on unreadable default_target_branch");
    assert!(
        open_err.contains("refs/heads/develop"),
        "expected ref lookup error from TaskStore::open, got: {open_err}"
    );

    let ensure_err = TaskStore::ensure_checkout(&opened, &env).expect_err(
        "TaskStore::ensure_checkout must fail closed on unreadable default_target_branch",
    );
    assert!(
        ensure_err.contains("refs/heads/develop"),
        "expected ref lookup error from TaskStore::ensure_checkout, got: {ensure_err}"
    );
    assert!(
        !repo.join("tasks").exists(),
        "ensure_checkout must not create tasks/ when default_target_branch lookup fails"
    );
}

#[test]
fn ensure_checkout_without_config_allows_missing_main_and_rejects_corrupt_main() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("unborn");
    let home = tmp.path().join("home");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(&home).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    let empty_tree = run_git(&repo, &["hash-object", "-t", "tree", "/dev/null"]);
    let empty_commit = run_git(
        &repo,
        &["commit-tree", empty_tree.trim(), "-m", "empty tasks"],
    );
    run_git(&repo, &["update-ref", BRANCH, empty_commit.trim(), ""]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    // Corrupt `refs/heads/main` must fail closed before checking out `tasks/`.
    let corrupt_main = opened.common_dir.join("refs/heads/main");
    fs::write(&corrupt_main, "not-a-valid-oid\n").unwrap();
    let ensure_err = TaskStore::ensure_checkout(&opened, &env)
        .expect_err("ensure_checkout must fail closed on corrupt default main ref");
    assert!(
        ensure_err.contains("refs/heads/main"),
        "expected ref lookup error from ensure_checkout, got: {ensure_err}"
    );
    assert!(!repo.join("tasks").exists());

    // Removing the corrupt ref leaves `main` absent; ensure_checkout succeeds.
    fs::remove_file(&corrupt_main).unwrap();
    let wt_path = TaskStore::ensure_checkout(&opened, &env)
        .expect("ensure_checkout must succeed when default main branch is absent");
    assert!(wt_path.is_dir());
}

#[test]
fn open_and_ensure_checkout_reject_default_target_ref_casing_mismatch() {
    // On case-insensitive filesystems (e.g. macOS APFS), a casing mismatch
    // between `default_target_branch` and the loose ref on disk fails closed
    // in both `TaskStore::open` and `TaskStore::ensure_checkout` rather than
    // silently skipping history-independence verification.
    let tmp = TempDir::new().unwrap();
    if !is_case_insensitive_fs(tmp.path()) {
        eprintln!(
            "skipping open_and_ensure_checkout_reject_default_target_ref_casing_mismatch: filesystem is case-sensitive"
        );
        return;
    }

    let (repo, home) = init_tasks_repo_with(&tmp, "DEF", Some("Main"), false);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

    let open_err = TaskStore::open(&opened, &env)
        .err()
        .expect("TaskStore::open must fail closed on default_target_branch casing mismatch");
    assert!(
        open_err.contains("reference casing mismatch for \"refs/heads/Main\""),
        "expected casing mismatch error from TaskStore::open, got: {open_err}"
    );

    let ensure_err = TaskStore::ensure_checkout(&opened, &env).expect_err(
        "TaskStore::ensure_checkout must fail closed on default_target_branch casing mismatch",
    );
    assert!(
        ensure_err.contains("reference casing mismatch for \"refs/heads/Main\""),
        "expected casing mismatch error from TaskStore::ensure_checkout, got: {ensure_err}"
    );
    assert!(
        !repo.join("tasks").exists(),
        "ensure_checkout must not create tasks/ on default_target_branch casing mismatch"
    );
}
