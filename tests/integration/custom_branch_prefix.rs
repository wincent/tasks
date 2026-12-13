use std::fs;
use std::path::PathBuf;

use crate::fixtures::{
    clean_env, find_task_worktree, init_tasks_repo, invoke_cli, run_git, test_sig_env,
};
use tasks::cli::workflow::{ensure_task_worktree, planned_worktree_parent};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::{read_head, reference_exact};
use tasks::store::TaskStore;
use tempfile::TempDir;

fn init_custom_slash_prefix_repo(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let (repo_dir, home) = init_tasks_repo(tmp, "FOO");
    // Configure mixed-case `task_branch_prefix: Greg-Hurrell` (normalizes to `Greg-Hurrell/`).
    let tasks_dir = repo_dir.join("tasks");
    fs::write(
        tasks_dir.join(".tasks.yml"),
        "prefix: FOO\ntask_branch_prefix: Greg-Hurrell\n",
    )
    .unwrap();
    run_git(&tasks_dir, &["add", ".tasks.yml"]);
    run_git(
        &tasks_dir,
        &["commit", "-m", "configure task_branch_prefix"],
    );
    (repo_dir, home)
}

#[test]
fn custom_task_branch_prefix_slash_reserves_task_namespace_and_allows_sibling_topics() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_custom_slash_prefix_repo(&tmp);

    // Narrow reservation: prefix D/F conflicts and task-branch patterns are rejected with exit 2.
    for bad_topic in [
        "Greg-Hurrell",
        "greg-hurrell",
        "Greg-Hurrell/foo-1",
        "greg-hurrell/FOO-1-123",
        "greg-hurrell/foo-1/sub",
    ] {
        let (code, _, err) = invoke_cli(
            &repo_dir,
            &home,
            &[
                "create",
                "Rejected topic",
                "--topic",
                bad_topic,
                "--body",
                "Body",
            ],
        );
        assert_eq!(
            code, 2,
            "expected exit 2 for reserved topic {bad_topic:?}, got {code}: {err}"
        );
    }
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["go", "Rejected go", "--topic", "Greg-Hurrell/foo-1"],
    );
    assert_eq!(code, 2, "expected exit 2 for go with reserved topic: {err}");

    // Sibling topics under `Greg-Hurrell/` and `task/` are accepted.
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Feature work",
            "--topic",
            "Greg-Hurrell/my-feature",
            "--body",
            "Body 1",
        ],
    );
    assert_eq!(code, 0, "sibling topic under custom prefix failed: {err}");

    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Task namespace topic allowed",
            "--topic",
            "task/allowed",
            "--body",
            "Body 2",
        ],
    );
    assert_eq!(
        code, 0,
        "task/ topic should be allowed with custom prefix: {err}"
    );
}

#[test]
fn custom_task_branch_prefix_slash_worktree_preserves_casing_and_creates_topic() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_custom_slash_prefix_repo(&tmp);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Feature work",
            "--topic",
            "Greg-Hurrell/my-feature",
            "--body",
            "Body 1",
        ],
    );
    assert_eq!(code, 0, "{err}");

    // Worktree creation preserves configured prefix casing in branch ref while keeping
    // `.agent-worktrees/foo-1-<u32>` directory and admin names unchanged.
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(store.config.task_branch_prefix, "Greg-Hurrell/");

    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    let wt1_name = wt1.file_name().unwrap().to_str().unwrap().to_owned();
    assert!(
        wt1_name.starts_with("foo-1-"),
        "worktree dir name must remain <prefix>-<num>-<u32>, got {wt1_name:?}"
    );
    assert_eq!(
        wt1.parent(),
        Some(planned_worktree_parent(&opened).as_path())
    );
    let expected_branch1 = format!("refs/heads/Greg-Hurrell/{wt1_name}");
    let wt1_open = open_fail_closed(&wt1, &env, &OpenHooks::default()).unwrap();
    assert_eq!(
        read_head(&wt1_open).unwrap().branch.as_deref(),
        Some(expected_branch1.as_str())
    );
    assert!(
        reference_exact(&opened, "refs/heads/Greg-Hurrell/my-feature").is_ok(),
        "deferred sibling topic branch should be created"
    );

    let found1 = find_task_worktree(&opened, &env, &store.config.task_branch_prefix, "FOO-1")
        .unwrap()
        .unwrap();
    assert_eq!(found1.0, wt1_name);
}

#[test]
fn custom_task_branch_prefix_slash_custom_worktree_rerun_resets_merged_branch() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_custom_slash_prefix_repo(&tmp);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Custom wt task", "--body", "Body 1"],
    );
    assert_eq!(code, 0, "{err}");

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    let main_v1 = run_git(&repo_dir, &["rev-parse", "main"]).trim().to_owned();
    fs::write(repo_dir.join("main-advance.txt"), "v2\n").unwrap();
    run_git(&repo_dir, &["add", "main-advance.txt"]);
    run_git(&repo_dir, &["commit", "-m", "advance main"]);
    let main_v2 = run_git(&repo_dir, &["rev-parse", "main"]).trim().to_owned();

    run_git(&repo_dir, &["branch", "Greg-Hurrell/foo-1", &main_v1]);
    let custom_wt = tmp.path().join("custom-foo-1");
    let task1 = store.read(1).unwrap();
    let wt = ensure_task_worktree(
        &opened,
        &env,
        &store,
        &task1,
        Some(&custom_wt),
        &test_sig_env(),
    )
    .unwrap();
    assert_eq!(wt, custom_wt);
    assert_eq!(
        run_git(&custom_wt, &["rev-parse", "HEAD"]).trim(),
        main_v2,
        "custom worktree rerun must reset merged unsuffixed custom-prefix branch to current main"
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/Greg-Hurrell/foo-1"]).trim(),
        main_v2
    );
}

#[test]
fn custom_task_branch_prefix_slash_merge_infers_only_matching_task_branches() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_custom_slash_prefix_repo(&tmp);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Feature work",
            "--topic",
            "Greg-Hurrell/my-feature",
            "--body",
            "Body 1",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();

    // `tasks merge` without NUMBER infers task 1 from custom-prefix worktree.
    fs::write(wt1.join("feature.txt"), "custom prefix work\n").unwrap();
    run_git(&wt1, &["add", "feature.txt"]);
    run_git(&wt1, &["commit", "-m", "work on custom prefix branch"]);
    let (code, _, err) = invoke_cli(&wt1, &home, &["merge"]);
    assert_eq!(
        code, 0,
        "tasks merge without NUMBER from custom-prefix worktree failed: {err}"
    );
    assert_eq!(
        run_git(&repo_dir, &["show", "Greg-Hurrell/my-feature:feature.txt"]),
        "custom prefix work\n"
    );

    // Sibling topic branch does not infer a task number.
    let topic_wt = tmp.path().join("topic-wt");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            topic_wt.to_str().unwrap(),
            "Greg-Hurrell/my-feature",
        ],
    );
    let (code, _, err) = invoke_cli(&topic_wt, &home, &["merge"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("cannot infer task from current branch"),
        "expected inference refusal on sibling topic branch, got: {err}"
    );
    run_git(
        &repo_dir,
        &["worktree", "remove", topic_wt.to_str().unwrap()],
    );

    // Legacy `task/` branch is NOT matched when custom prefix is configured.
    run_git(&repo_dir, &["branch", "task/foo-2", "main"]);
    let legacy_wt = tmp.path().join("legacy-wt");
    run_git(
        &repo_dir,
        &["worktree", "add", legacy_wt.to_str().unwrap(), "task/foo-2"],
    );
    let (code, _, err) = invoke_cli(&legacy_wt, &home, &["merge"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("cannot infer task from current branch"),
        "legacy task/ branch must not match under custom prefix, got: {err}"
    );
}

#[test]
fn custom_task_branch_prefix_slash_cleanup_targets_only_matching_task_branches() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_custom_slash_prefix_repo(&tmp);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Feature work",
            "--topic",
            "Greg-Hurrell/my-feature",
            "--body",
            "Body 1",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    let wt1_name = wt1.file_name().unwrap().to_str().unwrap().to_owned();
    let expected_branch1 = format!("refs/heads/Greg-Hurrell/{wt1_name}");

    fs::write(wt1.join("feature.txt"), "custom prefix work\n").unwrap();
    run_git(&wt1, &["add", "feature.txt"]);
    run_git(&wt1, &["commit", "-m", "work on custom prefix branch"]);
    let (code, _, err) = invoke_cli(&wt1, &home, &["merge"]);
    assert_eq!(code, 0, "{err}");

    run_git(&repo_dir, &["branch", "Greg-Hurrell/foo-2", "main"]);
    run_git(&repo_dir, &["branch", "Greg-Hurrell/foo-notes", "main"]);
    run_git(&repo_dir, &["branch", "task/foo-2", "main"]);

    // `tasks cleanup` removes merged custom-prefix task branches/worktrees while
    // leaving sibling `<handle>/<topic>`, non-task branches, and legacy `task/` untouched.
    let (code, prev_out, prev_err) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0, "{prev_err}");
    let short_branch1 = expected_branch1.strip_prefix("refs/heads/").unwrap();
    assert!(
        prev_out.contains(&format!("Would remove branch {short_branch1}")),
        "got: {prev_out}"
    );
    assert!(
        prev_out.contains("Would remove branch Greg-Hurrell/foo-2"),
        "got: {prev_out}"
    );
    assert!(
        !prev_out.contains("Greg-Hurrell/my-feature"),
        "got: {prev_out}"
    );
    assert!(
        !prev_out.contains("Greg-Hurrell/foo-notes"),
        "got: {prev_out}"
    );
    assert!(!prev_out.contains("task/foo-2"), "got: {prev_out}");

    let (code, apply_out, apply_err) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "{apply_err}");
    assert!(
        apply_out.contains(&format!("Removed branch {short_branch1}")),
        "got: {apply_out}"
    );
    assert!(
        apply_out.contains("Removed branch Greg-Hurrell/foo-2"),
        "got: {apply_out}"
    );

    let opened_after = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    assert!(!wt1.exists());
    assert!(reference_exact(&opened_after, &expected_branch1).is_err());
    assert!(reference_exact(&opened_after, "refs/heads/Greg-Hurrell/foo-2").is_err());
    assert!(reference_exact(&opened_after, "refs/heads/Greg-Hurrell/my-feature").is_ok());
    assert!(reference_exact(&opened_after, "refs/heads/Greg-Hurrell/foo-notes").is_ok());
    assert!(reference_exact(&opened_after, "refs/heads/task/foo-2").is_ok());
}

#[test]
fn custom_task_branch_prefix_hyphen_worktrees_topics_merge_and_cleanup() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "FOO");

    let tasks_dir = repo_dir.join("tasks");
    fs::write(
        tasks_dir.join(".tasks.yml"),
        "prefix: FOO\ntask_branch_prefix: greg-hurrell-\n",
    )
    .unwrap();
    run_git(&tasks_dir, &["add", ".tasks.yml"]);
    run_git(&tasks_dir, &["commit", "-m", "configure hyphen prefix"]);

    // Reserved hyphen patterns fail with exit 2; non-conflicting sibling topics succeed.
    for bad_topic in [
        "greg-hurrell-foo-1",
        "greg-hurrell-foo-1-999",
        "greg-hurrell-foo-1/sub",
    ] {
        let (code, _, err) = invoke_cli(
            &repo_dir,
            &home,
            &["create", "Bad", "--topic", bad_topic, "--body", "Body"],
        );
        assert_eq!(code, 2, "expected exit 2 for {bad_topic:?}: {err}");
    }

    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Hyphen prefix task",
            "--topic",
            "greg-hurrell/my-feature",
            "--body",
            "Body",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Handle stem topic",
            "--topic",
            "greg-hurrell",
            "--body",
            "Body 2",
        ],
    );
    assert_eq!(
        code, 0,
        "handle stem without slash must be allowed with hyphen prefix: {err}"
    );

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(store.config.task_branch_prefix, "greg-hurrell-");

    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    let wt1_name = wt1.file_name().unwrap().to_str().unwrap().to_owned();
    assert!(wt1_name.starts_with("foo-1-"));
    let expected_branch1 = format!("refs/heads/greg-hurrell-{wt1_name}");
    let wt1_open = open_fail_closed(&wt1, &env, &OpenHooks::default()).unwrap();
    assert_eq!(
        read_head(&wt1_open).unwrap().branch.as_deref(),
        Some(expected_branch1.as_str())
    );

    // Merge via branch inference and clean up while preserving sibling hyphen/slash branches.
    fs::write(wt1.join("dash.txt"), "hyphen work\n").unwrap();
    run_git(&wt1, &["add", "dash.txt"]);
    run_git(&wt1, &["commit", "-m", "work on hyphen prefix branch"]);
    let (code, _, err) = invoke_cli(&wt1, &home, &["merge"]);
    assert_eq!(code, 0, "tasks merge failed: {err}");
    assert_eq!(
        run_git(&repo_dir, &["show", "greg-hurrell/my-feature:dash.txt"]),
        "hyphen work\n"
    );

    run_git(&repo_dir, &["branch", "greg-hurrell-notes", "main"]);
    let (code, apply_out, apply_err) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "{apply_err}");
    let short_branch1 = expected_branch1.strip_prefix("refs/heads/").unwrap();
    assert!(
        apply_out.contains(&format!("Removed branch {short_branch1}")),
        "got: {apply_out}"
    );

    let opened_after = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    assert!(reference_exact(&opened_after, &expected_branch1).is_err());
    assert!(reference_exact(&opened_after, "refs/heads/greg-hurrell/my-feature").is_ok());
    assert!(reference_exact(&opened_after, "refs/heads/greg-hurrell-notes").is_ok());
}
