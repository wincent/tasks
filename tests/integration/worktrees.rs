use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;

use crate::common::make_fifo;
use crate::fixtures::{
    PermissionsGuard, apply_cleanup, clean_env, clean_env_minimal, commit_files,
    commit_tree_plumbing, create_task_record, env_with_counted, find_task_worktree, init_git_repo,
    init_tasks_repo, init_tasks_repo_with, invoke_cli, is_case_insensitive_fs, merge_task,
    open_default, remove_worktree, run_git, skip_if_root, snapshot_tree, test_sig_env,
};
use gix::objs::tree::{Entry as TreeEntryObj, EntryKind};
use gix::prelude::Write as ObjWrite;
use tasks::cli::workflow::{
    TaskSessionRecord, ensure_task_worktree, planned_worktree_parent, run_cleanup,
    write_task_session,
};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{
    ConfigRecord, ConfigScope, DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed,
};
use tasks::inspect::{
    ExpectedWorktreePaths, STATUS_WT_MODIFIED, read_head, reference_exact, references_with_prefix,
    remove_worktree_with_cwd, status_and_index_audit,
};
use tasks::state::{StateLock, repo_state_dir};
use tasks::store::TaskStore;
use tasks::terminal::Presentation;
use tasks::worktrees::{
    ActorSignature, WorktreeInfo, add_attached_worktree, add_detached_worktree_with_committer,
    list_worktrees, preflight_worktree_tree,
};
use tempfile::TempDir;

#[test]
fn worktrees_materialize_submodule_commit_entry_as_empty_dir() {
    let tmp = TempDir::new().unwrap();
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

    // Target tree with untouched.txt, updated changed.txt, and a submodule
    // (Mode::COMMIT pointing to an OID NOT in this ODB).
    let fake_submod_oid =
        gix::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
    let v2_blob = opened.repo.write_blob(b"v2\n").unwrap().detach();
    let mut editor = opened.repo.edit_tree(base_tree).unwrap();
    editor
        .upsert("changed.txt", EntryKind::Blob, v2_blob)
        .unwrap();
    editor
        .upsert("libs/submod", EntryKind::Commit, fake_submod_oid)
        .unwrap();
    let submod_tree = editor.write().unwrap().detach();

    let submod_commit_id = opened
        .repo
        .write_object(gix::objs::Commit {
            tree: submod_tree,
            parents: vec![base_commit_id].into(),
            author: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(1_700_000_100, 0),
            },
            committer: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(1_700_000_100, 0),
            },
            encoding: None,
            message: "add submodule\n".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();
    run_git(
        &repo_dir,
        &[
            "update-ref",
            "refs/heads/with-submod",
            &submod_commit_id.to_string(),
        ],
    );

    // Attached worktree materializes Mode::COMMIT as an empty dir (never calling find_blob).
    let wt_attached = tmp.path().join("wt-attached");
    add_attached_worktree(
        &opened,
        &env,
        "wt-attached",
        &wt_attached,
        "refs/heads/with-submod",
    )
    .unwrap();
    assert!(wt_attached.join("libs/submod").is_dir());
    assert!(
        fs::read_dir(wt_attached.join("libs/submod"))
            .unwrap()
            .next()
            .is_none()
    );

    // Detached worktree also materializes Mode::COMMIT as an empty dir.
    let wt_detached = tmp.path().join("wt-detached");
    let committer = ActorSignature {
        name: "Tester".to_string(),
        email: "tester@example.invalid".to_string(),
        unix_seconds: 1_700_000_200,
        offset_minutes: 0,
    };
    add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-detached",
        &wt_detached,
        submod_commit_id,
        &committer,
        None,
    )
    .unwrap();
    assert!(wt_detached.join("libs/submod").is_dir());
}

#[test]
fn add_attached_worktree_writes_initial_head_reflog_respecting_log_all_ref_updates() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Reflog Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "reflog@example.invalid"],
    );
    fs::write(repo_dir.join("a.txt"), "hello\n").unwrap();
    run_git(&repo_dir, &["add", "a.txt"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);
    run_git(&repo_dir, &["branch", "b1"]);
    run_git(&repo_dir, &["branch", "b2"]);
    let tip = run_git(&repo_dir, &["rev-parse", "HEAD"])
        .trim()
        .to_string();

    let env = clean_env(tmp.path());

    // 1. Default (core.logAllRefUpdates unset -> enabled for non-bare worktree): logs/HEAD written.
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let wt1 = tmp.path().join("wt1");
    add_attached_worktree(&opened, &env, "wt1", &wt1, "refs/heads/b1").unwrap();
    let head_log1 = opened.common_dir.join("worktrees/wt1/logs/HEAD");
    assert!(head_log1.is_file(), "expected initial logs/HEAD reflog");
    let log_text = fs::read_to_string(&head_log1).unwrap();
    assert!(log_text.contains(&tip), "log missing tip: {log_text}");
    assert!(
        log_text.contains("Reflog Tester <reflog@example.invalid>"),
        "log missing actor: {log_text}"
    );
    let git_reflog = run_git(&wt1, &["reflog", "show", "HEAD"]);
    assert!(
        git_reflog.contains("HEAD@{0}"),
        "git reflog could not parse initial HEAD reflog: {git_reflog}"
    );

    // 2. core.logAllRefUpdates = false -> logs/HEAD MUST NOT be created.
    run_git(&repo_dir, &["config", "core.logAllRefUpdates", "false"]);
    let opened_no_log = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let wt2 = tmp.path().join("wt2");
    add_attached_worktree(&opened_no_log, &env, "wt2", &wt2, "refs/heads/b2").unwrap();
    assert!(
        !opened_no_log
            .common_dir
            .join("worktrees/wt2/logs/HEAD")
            .exists(),
        "logs/HEAD must not be created when core.logAllRefUpdates=false"
    );
}

fn init_dot_agent_worktrees_repo(tmp: &TempDir) -> (PathBuf, DiscoveryEnv) {
    let repo_dir = fs::canonicalize(init_tasks_repo_with(tmp, "T", Some("main"), true).0).unwrap();
    let env = clean_env(tmp.path());
    // Mirror global Git ignore convention for `.agent-worktrees/`
    // (intentionally NOT ignoring `agent-worktrees/` without a leading dot).
    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    fs::write(info_dir.join("exclude"), "/tasks/\n/.agent-worktrees/\n").unwrap();
    (repo_dir, env)
}

#[test]
fn ensure_task_worktree_creates_dot_agent_worktrees_unique_dir_and_keeps_primary_clean() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, env) = init_dot_agent_worktrees_repo(&tmp);
    create_task_record(&repo_dir, &env, "T", 1, "Worktree placement", None);

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    let expected_parent = repo_dir.join(".agent-worktrees");
    assert_eq!(planned_worktree_parent(&opened), expected_parent);

    // Auto-created worktree lives under `.agent-worktrees/t-1-<suffix>` with matching branch.
    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    assert!(
        !repo_dir.join("agent-worktrees").exists(),
        "must not create un-dotted agent-worktrees/ in primary checkout"
    );
    let parent_meta = fs::symlink_metadata(&expected_parent).unwrap();
    assert!(parent_meta.file_type().is_dir());
    assert!(!parent_meta.file_type().is_symlink());
    let parent_mode = parent_meta.permissions().mode() & 0o777;
    assert_eq!(parent_mode & 0o700, 0o700);
    assert_eq!(parent_mode & !0o755, 0);

    assert_eq!(wt1.parent(), Some(expected_parent.as_path()));
    let wt1_name = wt1.file_name().unwrap().to_str().unwrap().to_owned();
    assert!(
        wt1_name.starts_with("t-1-") && wt1_name.len() > "t-1-".len(),
        "expected unique t-1-<suffix> dir name, got {wt1_name:?}"
    );
    let wt1_open = open_fail_closed(&wt1, &env, &OpenHooks::default()).unwrap();
    let wt1_head = read_head(&wt1_open).unwrap();
    let expected_branch1 = format!("refs/heads/task/{wt1_name}");
    assert_eq!(wt1_head.branch.as_deref(), Some(expected_branch1.as_str()));

    // Primary checkout remains clean in both `git status` and internal status audit.
    let git_status = run_git(&repo_dir, &["status", "--porcelain"]);
    assert!(
        git_status.trim().is_empty(),
        "primary git status should be clean, got: {git_status:?}"
    );
    let (changes, audit) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(
        changes.is_empty() && !audit.has_conflicts,
        "internal status audit should be clean, got: {changes:?}"
    );

    // Subsequent ensure_task_worktree and find_task_worktree reuse the existing checkout.
    let found1 = find_task_worktree(&opened, &env, &store.config.task_branch_prefix, "T-1")
        .unwrap()
        .unwrap();
    assert_eq!(found1.0, wt1_name);
    assert_eq!(
        fs::canonicalize(&found1.1).unwrap(),
        fs::canonicalize(&wt1).unwrap()
    );
    let wt1_again =
        ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    assert_eq!(
        fs::canonicalize(&wt1_again).unwrap(),
        fs::canonicalize(&wt1).unwrap()
    );
}

#[test]
fn ensure_task_worktree_avoids_collision_with_preexisting_directory() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, env) = init_dot_agent_worktrees_repo(&tmp);
    create_task_record(&repo_dir, &env, "T", 2, "Collision avoidance", None);

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    let expected_parent = repo_dir.join(".agent-worktrees");
    let pre_existing = expected_parent.join("t-2");
    fs::create_dir_all(&pre_existing).unwrap();
    fs::write(pre_existing.join("sentinel.txt"), b"keep me").unwrap();

    let task2 = store.read(2).unwrap();
    let wt2 = ensure_task_worktree(&opened, &env, &store, &task2, None, &test_sig_env()).unwrap();
    assert_ne!(wt2, pre_existing);
    assert_eq!(wt2.parent(), Some(expected_parent.as_path()));
    assert!(pre_existing.join("sentinel.txt").is_file());
}

#[test]
fn ensure_task_worktree_reuses_legacy_unsuffixed_linked_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, env) = init_dot_agent_worktrees_repo(&tmp);
    create_task_record(&repo_dir, &env, "T", 3, "Legacy linked checkout", None);

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    run_git(&repo_dir, &["branch", "task/t-3", "main"]);
    let legacy_wt = tmp.path().join("legacy-t-3");
    run_git(
        &repo_dir,
        &["worktree", "add", legacy_wt.to_str().unwrap(), "task/t-3"],
    );

    let task3 = store.read(3).unwrap();
    let found3 = find_task_worktree(&opened, &env, &store.config.task_branch_prefix, "T-3")
        .unwrap()
        .unwrap();
    assert_eq!(
        fs::canonicalize(&found3.1).unwrap(),
        fs::canonicalize(&legacy_wt).unwrap()
    );
    let wt3 = ensure_task_worktree(&opened, &env, &store, &task3, None, &test_sig_env()).unwrap();
    assert_eq!(
        fs::canonicalize(&wt3).unwrap(),
        fs::canonicalize(&legacy_wt).unwrap()
    );
}

#[test]
fn merge_inside_suffixed_worktree_keeps_checkout_until_cleanup_from_primary() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, env) = init_dot_agent_worktrees_repo(&tmp);
    create_task_record(&repo_dir, &env, "T", 1, "Worktree merge", None);

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    let wt1_name = wt1.file_name().unwrap().to_str().unwrap().to_owned();
    let expected_branch1 = format!("refs/heads/task/{wt1_name}");

    fs::write(wt1.join("feature.txt"), b"hello from suffixed wt\n").unwrap();
    run_git(&wt1, &["add", "feature.txt"]);
    run_git(&wt1, &["commit", "-m", "add feature"]);
    {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut ctx = CliContext {
            cwd: wt1.clone(),
            env: env.clone(),
            sig_env: test_sig_env(),
            xdg_config_home: None,
            pi_coding_agent_dir: None,
            pi_coding_agent_session_dir: None,
            stdin_is_tty: false,
            stdout_is_tty: false,
            stderr_is_tty: false,
            stdout_columns: 0,
            stderr_columns: 0,
            tmux: None,
            term: None,
            no_color: None,
            terminal_status_env: None,
            stdin: None,
            stdout: &mut out,
            stderr: &mut err,
            detached_ready_file: None,
        };
        let code = run_cli(&["merge".to_string()], &mut ctx);
        let err_str = String::from_utf8_lossy(&err);
        assert_eq!(code, 0, "merge from suffixed worktree failed: {err_str}");
        assert!(
            err_str.contains("Kept checkout") && err_str.contains("current directory is inside"),
            "expected Kept checkout notice when merging from inside worktree, got: {err_str}"
        );
    }
    assert!(
        wt1.exists(),
        "suffixed task worktree must be kept when cwd is inside it"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("feature.txt")).unwrap(),
        "hello from suffixed wt\n"
    );

    let opened_after = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store_after = TaskStore::open(&opened_after, &env).unwrap();
    let mut preview_out = Vec::new();
    let preview_removals = run_cleanup(
        &repo_dir,
        &opened_after,
        &env,
        &store_after.config.prefix,
        &store_after.config.task_branch_prefix,
        Some(1),
        false,
        &test_sig_env(),
        &mut preview_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let preview_str = String::from_utf8(preview_out).unwrap();
    let expected_short = expected_branch1
        .strip_prefix("refs/heads/")
        .unwrap_or(&expected_branch1);
    assert_eq!(preview_removals, 2, "got: {preview_str}");
    assert!(
        preview_str.contains(&format!("Would remove branch {expected_short}")),
        "got: {preview_str}"
    );
    let mut cleanup_out = Vec::new();
    apply_cleanup(
        &repo_dir,
        &opened_after,
        &env,
        &store_after.config.prefix,
        &store_after.config.task_branch_prefix,
        Some(1),
        &test_sig_env(),
        &mut cleanup_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    assert!(
        !wt1.exists(),
        "suffixed task worktree should be removed by apply_cleanup from repo_dir"
    );
    assert!(
        !opened.common_dir.join("worktrees").join(&wt1_name).exists(),
        "suffixed worktree admin dir should be removed by apply_cleanup"
    );
    assert!(reference_exact(&opened_after, &expected_branch1).is_err());
}

#[test]
fn ensure_task_worktree_resumes_retained_unmerged_branch_in_new_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, env) = init_dot_agent_worktrees_repo(&tmp);
    create_task_record(&repo_dir, &env, "T", 4, "Retained unmerged branch", None);

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let expected_parent = repo_dir.join(".agent-worktrees");

    let task4 = store.read(4).unwrap();
    let wt4_first =
        ensure_task_worktree(&opened, &env, &store, &task4, None, &test_sig_env()).unwrap();
    let wt4_first_open = open_fail_closed(&wt4_first, &env, &OpenHooks::default()).unwrap();
    let retained_branch = read_head(&wt4_first_open).unwrap().branch.unwrap();
    fs::write(wt4_first.join("wip.txt"), b"unmerged wip\n").unwrap();
    run_git(&wt4_first, &["add", "wip.txt"]);
    run_git(&wt4_first, &["commit", "-m", "wip"]);
    run_git(
        &repo_dir,
        &["worktree", "remove", wt4_first.to_str().unwrap()],
    );
    assert!(!wt4_first.exists());

    let wt4_second =
        ensure_task_worktree(&opened, &env, &store, &task4, None, &test_sig_env()).unwrap();
    assert_eq!(wt4_second.parent(), Some(expected_parent.as_path()));
    let wt4_second_open = open_fail_closed(&wt4_second, &env, &OpenHooks::default()).unwrap();
    assert_eq!(
        read_head(&wt4_second_open).unwrap().branch.as_deref(),
        Some(retained_branch.as_str())
    );
    assert_eq!(
        fs::read_to_string(wt4_second.join("wip.txt")).unwrap(),
        "unmerged wip\n"
    );
}

#[test]
fn ensure_task_worktree_refuses_symlink_and_non_directory_parent() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = fs::canonicalize(init_tasks_repo_with(&tmp, "T", Some("main"), true).0).unwrap();
    let env = clean_env(tmp.path());
    create_task_record(&repo_dir, &env, "T", 1, "Symlink refusal", None);

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let task = store.read(1).unwrap();
    let dot_parent = repo_dir.join(".agent-worktrees");

    // 1. Symlink pointing to an existing outside directory must be refused before branch creation.
    let outside = tmp.path().join("outside-target");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &dot_parent).unwrap();
    let err =
        ensure_task_worktree(&opened, &env, &store, &task, None, &test_sig_env()).unwrap_err();
    assert!(
        err.contains("must not be a symlink"),
        "expected symlink refusal, got: {err}"
    );
    assert!(
        fs::read_dir(&outside).unwrap().next().is_none(),
        "outside symlink target must remain untouched"
    );
    assert!(
        references_with_prefix(&opened, "refs/heads/task/")
            .unwrap()
            .is_empty(),
        "no task branch may be created when .agent-worktrees validation fails"
    );
    fs::remove_file(&dot_parent).unwrap();

    // 2. Dangling symlink must also be refused.
    symlink(tmp.path().join("missing-target"), &dot_parent).unwrap();
    let err =
        ensure_task_worktree(&opened, &env, &store, &task, None, &test_sig_env()).unwrap_err();
    assert!(
        err.contains("must not be a symlink"),
        "expected dangling symlink refusal, got: {err}"
    );
    assert!(
        references_with_prefix(&opened, "refs/heads/task/")
            .unwrap()
            .is_empty()
    );
    fs::remove_file(&dot_parent).unwrap();

    // 3. Regular file at `.agent-worktrees` must be refused.
    fs::write(&dot_parent, b"not a directory").unwrap();
    let err =
        ensure_task_worktree(&opened, &env, &store, &task, None, &test_sig_env()).unwrap_err();
    assert!(
        err.contains("must be a directory"),
        "expected non-directory refusal, got: {err}"
    );
    assert!(
        references_with_prefix(&opened, "refs/heads/task/")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn worktree_inventory_includes_locked_and_missing() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(&repo_dir, &[("a.txt", "hello\n")], "init");

    let wt_ok = tmp.path().join("wt-a-ok");
    let wt_locked = tmp.path().join("wt-b-locked");
    let wt_missing = tmp.path().join("wt-c-missing");
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b1", wt_ok.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b2", wt_locked.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &["worktree", "lock", wt_locked.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "b3", wt_missing.to_str().unwrap()],
    );
    fs::remove_dir_all(&wt_missing).unwrap();

    let opened = open_default(&repo_dir);
    let list = list_worktrees(&opened).unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].name, "wt-a-ok");
    assert!(!list[0].locked && list[0].invalid_reason.is_none());
    assert_eq!(list[1].name, "wt-b-locked");
    assert!(list[1].locked && list[1].invalid_reason.is_none());
    assert_eq!(list[2].name, "wt-c-missing");
    assert!(!list[2].locked && list[2].invalid_reason.is_some());
}

#[test]
fn detached_worktree_uses_final_frozen_configuration() {
    for mode in ["branch-transform", "branch-filter", "frozen-gitdir"] {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        init_git_repo(&repo_dir, false);
        run_git(&repo_dir, &["config", "core.autocrlf", "false"]);
        run_git(&repo_dir, &["config", "core.logAllRefUpdates", "true"]);

        let tip = commit_files(
            &repo_dir,
            &[
                (".gitattributes", "*.txt text filter=future\n"),
                ("file.txt", "line\n"),
            ],
            "target",
        );
        // Move main forward so target != HEAD.
        commit_files(&repo_dir, &[("other.txt", "source\n")], "head");

        let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();
        let include = tmp.path().join("candidate.config");
        let data = if mode == "branch-filter" {
            "[filter \"future\"]\nsmudge = must-not-run\nrequired = true\n"
        } else {
            "[core]\nautocrlf = true\n"
        };
        fs::write(&include, data).unwrap();

        let key = if mode == "frozen-gitdir" {
            format!(
                "includeIf.gitdir:{}.path",
                common_dir.join("worktrees/child").display()
            )
        } else {
            "includeIf.onbranch:task/child.path".to_string()
        };
        let env = env_with_counted(&[(&key, include.to_str().unwrap())]);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        let dest = tmp.path().join("child");
        let committer = ActorSignature {
            name: "Detached Committer".to_string(),
            email: "committer@example.invalid".to_string(),
            unix_seconds: 1700000123,
            offset_minutes: -270, // -0430
        };

        let mut prep_fn = || -> Result<(), String> {
            if mode == "frozen-gitdir" {
                // Overwrite the included file AFTER admission with opposite CRLF!
                // Frozen config MUST still produce CRLF.
                fs::write(&include, "[core]\nautocrlf = false\n").map_err(|e| e.to_string())?;
            }
            Ok(())
        };

        add_detached_worktree_with_committer(
            &opened,
            &env,
            "child",
            &dest,
            tip,
            &committer,
            Some(&mut prep_fn),
        )
        .unwrap_or_else(|e| panic!("mode {mode} failed: {e}"));

        let got = fs::read_to_string(dest.join("file.txt")).unwrap();
        let want = if mode == "frozen-gitdir" {
            "line\r\n"
        } else {
            "line\n"
        };
        assert_eq!(got, want, "mode {mode}: checkout content mismatch");

        // Verify detached HEAD, no transient branch, and exact reflog committer!
        let head_txt = fs::read_to_string(common_dir.join("worktrees/child/HEAD")).unwrap();
        assert_eq!(head_txt.trim(), tip.to_string());
        let reflog = fs::read_to_string(common_dir.join("worktrees/child/logs/HEAD")).unwrap();
        assert!(
            reflog.contains("Detached Committer <committer@example.invalid> 1700000123 -0430\tdetach integration candidate"),
            "unexpected reflog: {reflog}"
        );
        assert!(
            !common_dir.join("refs/heads/task").exists(),
            "no transient task branch should be created"
        );
    }
}

#[test]
fn detached_worktree_admission_is_read_only_and_preserves_collisions() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    run_git(&repo_dir, &["config", "core.autocrlf", "false"]);
    let plain_tip = commit_files(
        &repo_dir,
        &[(".gitattributes", ""), ("file.txt", "line\n")],
        "plain",
    );
    let filter_tip = commit_tree_plumbing(
        &repo_dir,
        Some(plain_tip),
        &[
            (".gitattributes", "*.txt filter=future\n"),
            ("file.txt", "line\n"),
        ],
        "filter",
    );
    let enc_tip = commit_tree_plumbing(
        &repo_dir,
        Some(plain_tip),
        &[
            (
                ".gitattributes",
                "*.txt working-tree-encoding=NOT-A-CHARSET\n",
            ),
            ("file.txt", "line\n"),
        ],
        "bad-enc",
    );
    let utf16_tip = commit_tree_plumbing(
        &repo_dir,
        Some(plain_tip),
        &[
            (
                ".gitattributes",
                "*.txt working-tree-encoding=UTF-16LE-BOM\n",
            ),
            ("file.txt", "hello\n"),
        ],
        "utf16",
    );

    let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();
    let good_sig = ActorSignature {
        name: "Actor".into(),
        email: "a@example.invalid".into(),
        unix_seconds: 1700000000,
        offset_minutes: 0,
    };

    for mode in ["invalid-name", "missing-email", "filter", "encoding"] {
        let include = tmp.path().join(format!("{mode}.cfg"));
        let (tip, cfg_data, sig, want) = match mode {
            "invalid-name" => (
                plain_tip,
                "[core]\nautocrlf = false\n",
                ActorSignature {
                    name: "".into(),
                    ..good_sig.clone()
                },
                "create signature",
            ),
            "missing-email" => (
                plain_tip,
                "[core]\nautocrlf = false\n",
                ActorSignature {
                    email: "".into(),
                    ..good_sig.clone()
                },
                "create signature",
            ),
            "filter" => (
                filter_tip,
                "[filter \"future\"]\nsmudge = must-not-run\n",
                good_sig.clone(),
                "external filter",
            ),
            "encoding" => (
                enc_tip,
                "[core]\nautocrlf = false\n",
                good_sig.clone(),
                "encoding",
            ),
            _ => unreachable!(),
        };
        fs::write(&include, cfg_data).unwrap();
        let key = format!(
            "includeIf.gitdir:{}.path",
            common_dir.join("worktrees/child").display()
        );
        let env = env_with_counted(&[(&key, include.to_str().unwrap())]);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        let before = snapshot_tree(&[&repo_dir]);
        let mut prepared = false;
        let dest = tmp.path().join("new-parent/child");
        let mut prep = || -> Result<(), String> {
            prepared = true;
            fs::create_dir_all(dest.parent().unwrap()).map_err(|e| e.to_string())
        };
        let err = add_detached_worktree_with_committer(
            &opened,
            &env,
            "child",
            &dest,
            tip,
            &sig,
            Some(&mut prep),
        )
        .unwrap_err();
        assert!(
            err.contains(want),
            "mode {mode}: expected {want}, got: {err}"
        );
        assert!(
            !prepared,
            "mode {mode}: prepare_parent ran before admission!"
        );
        assert_eq!(
            before,
            snapshot_tree(&[&repo_dir]),
            "mode {mode}: mutated repo on refusal!"
        );
    }

    // Collision preservation: existing destination directory with precious file MUST NOT be removed!
    let collided = tmp.path().join("collided");
    fs::create_dir_all(&collided).unwrap();
    fs::write(collided.join("precious"), "keep-me").unwrap();
    let opened = open_default(&repo_dir);
    let err = add_detached_worktree_with_committer(
        &opened,
        &clean_env_minimal(),
        "collided",
        &collided,
        plain_tip,
        &good_sig,
        None,
    )
    .unwrap_err();
    assert!(err.contains("already exists"));
    assert_eq!(
        fs::read_to_string(collided.join("precious")).unwrap(),
        "keep-me"
    );

    // UTF-16LE-BOM working-tree-encoding via gix-filter:
    let utf16_dest = tmp.path().join("utf16-wt");
    add_detached_worktree_with_committer(
        &opened,
        &clean_env_minimal(),
        "utf16",
        &utf16_dest,
        utf16_tip,
        &good_sig,
        None,
    )
    .unwrap();
    let raw = fs::read(utf16_dest.join("file.txt")).unwrap();
    assert!(
        raw.starts_with(&[0xFF, 0xFE, b'h', 0x00]),
        "expected UTF-16LE-BOM, got: {raw:?}"
    );
}

#[test]
fn remove_worktree_protects_locked_dirty_ignored_flagged_and_midop() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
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
        &clean_env_minimal(),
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
    assert!(
        remove_worktree(
            &opened,
            &clean_env_minimal(),
            "wt-name",
            &expected,
            &head,
            false
        )
        .is_err()
    );
    fs::remove_file(wt_opened.git_dir.join("locked")).unwrap();

    // 2. Dirty file -> refused!
    fs::write(wt_dir.join("a.txt"), "modified\n").unwrap();
    let err = remove_worktree(
        &opened,
        &clean_env_minimal(),
        "wt-name",
        &expected,
        &head,
        false,
    )
    .unwrap_err();
    assert!(err.contains("unstaged"), "got: {err}");
    fs::write(wt_dir.join("a.txt"), "base\n").unwrap();

    // 3. ASSUME_VALID flag -> refused!
    run_git(&wt_dir, &["update-index", "--assume-unchanged", "a.txt"]);
    let err = remove_worktree(
        &opened,
        &clean_env_minimal(),
        "wt-name",
        &expected,
        &head,
        false,
    )
    .unwrap_err();
    assert!(err.contains("assume-unchanged"), "got: {err}");
    run_git(&wt_dir, &["update-index", "--no-assume-unchanged", "a.txt"]);

    // 4. MERGE_HEAD mid-operation marker -> refused!
    fs::write(
        wt_opened.git_dir.join("MERGE_HEAD"),
        "0000000000000000000000000000000000000000\n",
    )
    .unwrap();
    let err = remove_worktree(
        &opened,
        &clean_env_minimal(),
        "wt-name",
        &expected,
        &head,
        false,
    )
    .unwrap_err();
    assert!(err.contains("MERGE_HEAD"), "got: {err}");
    fs::remove_file(wt_opened.git_dir.join("MERGE_HEAD")).unwrap();

    // 5. Ignored file -> refused when discard_ignored=false, allowed when discard_ignored=true!
    fs::write(wt_dir.join("cache.ign"), "ignored-data\n").unwrap();
    let err = remove_worktree(
        &opened,
        &clean_env_minimal(),
        "wt-name",
        &expected,
        &head,
        false,
    )
    .unwrap_err();
    assert!(err.contains("ignored"), "got: {err}");
    assert!(wt_dir.exists());

    remove_worktree(
        &opened,
        &clean_env_minimal(),
        "wt-name",
        &expected,
        &head,
        true,
    )
    .unwrap();
    assert!(!wt_dir.exists());
    assert!(!repo_dir.join(".git/worktrees/wt-name").exists());
}

#[test]
fn remove_worktree_nested_repo_scan_skips_symlink_dirs_and_fails_closed_on_unreadable_dirs() {
    let tmp = TempDir::new().unwrap();
    let mut perms = PermissionsGuard::new();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(
        &repo_dir,
        &[(".gitignore", "ignored/\n"), ("README.md", "hello\n")],
        "initial",
    );

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // External targets outside the worktree: one is a Git repo, another is chmod 000.
    let outside_repo = tmp.path().join("outside-repo");
    init_git_repo(&outside_repo, false);
    let outside_locked = tmp.path().join("outside-locked");
    fs::create_dir(&outside_locked).unwrap();
    if !skip_if_root(
        "unreadable symlink target in remove_worktree_nested_repo_scan_skips_symlink_dirs_and_fails_closed_on_unreadable_dirs",
    ) {
        perms.set_mode(&outside_locked, 0o000, 0o755);
    }

    // 1. A worktree with gitignored symlinked directories pointing to an external
    //    Git repo and an unreadable external directory must NOT traverse those
    //    symlinks during nested-repo scanning, and removing the worktree must leave
    //    both external targets untouched.
    let wt_symlinks = tmp.path().join("wt-symlinks");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "wt-symlinks",
            wt_symlinks.to_str().unwrap(),
            "main",
        ],
    );
    fs::create_dir_all(wt_symlinks.join("ignored/sub")).unwrap();
    symlink(&outside_repo, wt_symlinks.join("ignored/sub/link-repo")).unwrap();
    symlink(&outside_locked, wt_symlinks.join("ignored/sub/link-locked")).unwrap();

    let wt_opened = open_fail_closed(&wt_symlinks, &env, &OpenHooks::default()).unwrap();
    let wt_head = read_head(&wt_opened).unwrap();
    let wt_expected = ExpectedWorktreePaths {
        git_dir: wt_opened.git_dir.clone(),
        common_dir: wt_opened.common_dir.clone(),
        work_dir: wt_symlinks.clone(),
    };
    remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-symlinks",
        &wt_expected,
        &wt_head,
        true,
        Some(&repo_dir),
    )
    .expect("symlinked directories must not trigger nested-repo or unreadable-dir errors");
    assert!(!wt_symlinks.exists());
    assert!(outside_repo.join(".git").exists());
    assert!(outside_locked.exists());

    // 2. A real subdirectory with a symlinked `.git` entry must still be detected as
    //    a nested Git repository and block removal.
    let wt_sym_git = tmp.path().join("wt-sym-git");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "wt-sym-git",
            wt_sym_git.to_str().unwrap(),
            "main",
        ],
    );
    let nested_dir = wt_sym_git.join("ignored/nested");
    fs::create_dir_all(&nested_dir).unwrap();
    symlink(&outside_repo, nested_dir.join(".git")).unwrap();

    let wt_opened = open_fail_closed(&wt_sym_git, &env, &OpenHooks::default()).unwrap();
    let wt_head = read_head(&wt_opened).unwrap();
    let wt_expected = ExpectedWorktreePaths {
        git_dir: wt_opened.git_dir.clone(),
        common_dir: wt_opened.common_dir.clone(),
        work_dir: wt_sym_git.clone(),
    };
    let err = remove_worktree_with_cwd(
        &opened,
        &env,
        "wt-sym-git",
        &wt_expected,
        &wt_head,
        true,
        Some(&repo_dir),
    )
    .unwrap_err();
    assert!(
        err.contains("nested Git repository at") && err.contains("nested"),
        "expected nested Git repository error for symlinked .git, got: {err}"
    );
    assert!(wt_sym_git.exists());

    // 3. A gitignored unreadable or non-traversable subdirectory must fail closed
    //    during pre-removal nested-repo scanning and preserve the worktree.
    if !skip_if_root(
        "unreadable ignored subdirectory check in remove_worktree_nested_repo_scan_skips_symlink_dirs_and_fails_closed_on_unreadable_dirs",
    ) {
        fs::remove_file(nested_dir.join(".git")).unwrap();
        for mode in [0o000, 0o444] {
            perms.set_mode(&nested_dir, mode, 0o755);
            let err = remove_worktree_with_cwd(
                &opened,
                &env,
                "wt-sym-git",
                &wt_expected,
                &wt_head,
                true,
                Some(&repo_dir),
            )
            .unwrap_err();
            perms.restore_now(&nested_dir);
            assert!(
                err.contains("inspect worktree directories"),
                "expected fail-closed error for ignored dir mode {mode:o}, got: {err}"
            );
            assert!(wt_sym_git.exists());
        }
    }
}

#[test]
fn ensure_task_worktree_deferred_topic_creation_and_rerun_after_merge() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "TOP");
    let env = clean_env(&home);

    // 1. Create a task targeting a not-yet-existing custom topic `feature/export`.
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Export CSV",
            "--topic",
            "feature/export",
            "--body",
            "Deferred topic creation.",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    assert!(
        reference_exact(&opened, "refs/heads/feature/export").is_err(),
        "topic branch creation must be deferred until launch"
    );

    // Advance `main` AFTER task creation; deferred topic must start from latest `main`!
    fs::write(repo_dir.join("main-v2.txt"), "v2\n").unwrap();
    run_git(&repo_dir, &["add", "main-v2.txt"]);
    run_git(&repo_dir, &["commit", "-m", "advance main"]);
    let main_v2 = run_git(&repo_dir, &["rev-parse", "refs/heads/main"])
        .trim()
        .to_owned();

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    let topic_tip = run_git(&repo_dir, &["rev-parse", "refs/heads/feature/export"])
        .trim()
        .to_owned();
    assert_eq!(
        topic_tip, main_v2,
        "deferred topic branch must be created at current default_target_branch"
    );
    let wt1_head = run_git(&wt1, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_eq!(wt1_head, main_v2);

    // Commit work on task 1 and merge into `feature/export` (main stays unchanged).
    fs::write(wt1.join("export.csv"), "a,b\n").unwrap();
    run_git(&wt1, &["add", "export.csv"]);
    run_git(&wt1, &["commit", "-m", "add export"]);
    let first_commit = run_git(&wt1, &["rev-parse", "HEAD"]).trim().to_owned();
    let wt1_open = open_fail_closed(&wt1, &env, &OpenHooks::default()).unwrap();
    let first_branch = read_head(&wt1_open).unwrap().branch.unwrap();
    let mut merge_out = Vec::new();
    merge_task(
        &opened,
        &env,
        &mut store,
        1,
        None,
        &test_sig_env(),
        &mut merge_out,
    )
    .unwrap();
    assert!(!wt1.exists());
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/feature/export"]).trim(),
        first_commit
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/main"]).trim(),
        main_v2
    );

    // 2. Advance `feature/export` with another commit, then rerun task 1 (auto-worktree):
    // must start at the current `feature/export` tip, not the stale merged branch tip!
    let topic_wt = tmp.path().join("topic-wt");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            topic_wt.to_str().unwrap(),
            "feature/export",
        ],
    );
    fs::write(topic_wt.join("meanwhile.txt"), "topic moved\n").unwrap();
    run_git(&topic_wt, &["add", "meanwhile.txt"]);
    run_git(&topic_wt, &["commit", "-m", "advance topic"]);
    let topic_v2 = run_git(&topic_wt, &["rev-parse", "HEAD"]).trim().to_owned();

    let opened2 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store2 = TaskStore::open(&opened2, &env).unwrap();
    let task1_refreshed = store2.read(1).unwrap();
    let wt1_rerun = ensure_task_worktree(
        &opened2,
        &env,
        &store2,
        &task1_refreshed,
        None,
        &test_sig_env(),
    )
    .unwrap();
    assert_eq!(
        run_git(&wt1_rerun, &["rev-parse", "HEAD"]).trim(),
        topic_v2,
        "rerun after merge must start at current destination tip"
    );
    // Old merged branch stays intact.
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", &first_branch]).trim(),
        first_commit
    );
    run_git(
        &repo_dir,
        &["worktree", "remove", wt1_rerun.to_str().unwrap()],
    );

    // 3. Rerun with custom `--worktree` when unsuffixed `refs/heads/task/top-2` exists at an
    // already-merged commit: resets `refs/heads/task/top-2` to current `main` tip!
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Custom wt rerun", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");
    let main_v1 = run_git(&repo_dir, &["rev-parse", "main~1"])
        .trim()
        .to_owned();
    run_git(&repo_dir, &["branch", "task/top-2", &main_v1]);
    let custom_wt = tmp.path().join("custom-top-2");
    let opened3 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store3 = TaskStore::open(&opened3, &env).unwrap();
    let task2 = store3.read(2).unwrap();
    let wt2 = ensure_task_worktree(
        &opened3,
        &env,
        &store3,
        &task2,
        Some(&custom_wt),
        &test_sig_env(),
    )
    .unwrap();
    assert_eq!(wt2, custom_wt);
    assert_eq!(
        run_git(&custom_wt, &["rev-parse", "HEAD"]).trim(),
        main_v2,
        "custom worktree rerun must reset merged task branch to current target tip"
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/top-2"]).trim(),
        main_v2
    );

    // 4. Deleting a recorded topic after task 1 already ran must NOT recreate it from `main`.
    run_git(
        &repo_dir,
        &["worktree", "remove", topic_wt.to_str().unwrap()],
    );
    run_git(&repo_dir, &["branch", "-D", "feature/export"]);
    let opened4 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store4 = TaskStore::open(&opened4, &env).unwrap();
    let err = ensure_task_worktree(
        &opened4,
        &env,
        &store4,
        &task1_refreshed,
        None,
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        err.contains("recorded topic") && err.contains("missing"),
        "expected missing recorded topic refusal, got: {err}"
    );
    assert!(reference_exact(&opened4, "refs/heads/feature/export").is_err());
}

fn init_worktree_metadata_repo(worktrees: &[(&str, &str)]) -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(&repo_dir, &[("a.txt", "hello\n")], "init");

    for (branch, dir_name) in worktrees {
        let wt_path = tmp.path().join(dir_name);
        run_git(
            &repo_dir,
            &["worktree", "add", "-b", branch, wt_path.to_str().unwrap()],
        );
    }

    let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();
    (tmp, repo_dir, common_dir)
}

fn find_worktree<'a>(list: &'a [WorktreeInfo], name: &str) -> &'a WorktreeInfo {
    list.iter()
        .find(|w| w.name == name)
        .unwrap_or_else(|| panic!("missing worktree entry {name}"))
}

fn assert_no_canary_leaks(list: &[WorktreeInfo], canaries: &[&str]) {
    for wt in list {
        let path_str = wt.path.display().to_string();
        let reason_str = wt.invalid_reason.as_deref().unwrap_or("");
        for canary in canaries {
            assert!(
                !path_str.contains(canary) && !reason_str.contains(canary),
                "worktree {} leaked canary {canary}: path={path_str:?}, reason={reason_str:?}",
                wt.name
            );
        }
    }
}

#[test]
fn list_worktrees_rejects_symlink_fifo_and_nonpath_gitdir_without_echoing_targets() {
    let (tmp, repo_dir, common_dir) = init_worktree_metadata_repo(&[
        ("b-gitdir-sym", "wt-gitdir-sym"),
        ("b-gitdir-dotgit-sym", "wt-gitdir-dotgit-sym"),
        ("b-gitdir-fifo", "wt-gitdir-fifo"),
        ("b-gitdir-nonpath", "wt-gitdir-nonpath"),
    ]);
    let worktrees_dir = common_dir.join("worktrees");

    let secret_plain = tmp.path().join("secret-plain.txt");
    let canary_plain = "CANARY_SECRET_PLAIN_9f3c";
    fs::write(&secret_plain, format!("{canary_plain}\n")).unwrap();

    let secret_dotgit = tmp.path().join("secret-dotgit.txt");
    let canary_dotgit = "CANARY_SECRET_DOTGIT_7e2a";
    fs::write(&secret_dotgit, format!("/{canary_dotgit}/.git\n")).unwrap();

    let admin_gitdir_sym = worktrees_dir.join("wt-gitdir-sym");
    fs::remove_file(admin_gitdir_sym.join("gitdir")).unwrap();
    symlink(&secret_plain, admin_gitdir_sym.join("gitdir")).unwrap();

    let admin_gitdir_dotgit_sym = worktrees_dir.join("wt-gitdir-dotgit-sym");
    fs::remove_file(admin_gitdir_dotgit_sym.join("gitdir")).unwrap();
    symlink(&secret_dotgit, admin_gitdir_dotgit_sym.join("gitdir")).unwrap();

    let admin_gitdir_fifo = worktrees_dir.join("wt-gitdir-fifo");
    fs::remove_file(admin_gitdir_fifo.join("gitdir")).unwrap();
    crate::common::make_fifo(&admin_gitdir_fifo.join("gitdir"));

    let admin_gitdir_nonpath = worktrees_dir.join("wt-gitdir-nonpath");
    let canary_nonpath = "CANARY_NONPATH_FILE_8c5e";
    fs::write(
        admin_gitdir_nonpath.join("gitdir"),
        format!("{canary_nonpath}\n"),
    )
    .unwrap();

    let opened = open_default(&repo_dir);
    let list = list_worktrees(&opened).unwrap();
    assert_eq!(list.len(), 4);

    for (name, admin_dir) in [
        ("wt-gitdir-sym", &admin_gitdir_sym),
        ("wt-gitdir-dotgit-sym", &admin_gitdir_dotgit_sym),
        ("wt-gitdir-fifo", &admin_gitdir_fifo),
        ("wt-gitdir-nonpath", &admin_gitdir_nonpath),
    ] {
        let wt = find_worktree(&list, name);
        assert_eq!(
            wt.path, *admin_dir,
            "{name} should fall back to admin path, not untrusted file bytes"
        );
        assert!(wt.invalid_reason.is_some(), "{name} must be marked invalid");
    }

    assert_no_canary_leaks(&list, &[canary_plain, canary_dotgit, canary_nonpath]);
}

#[test]
fn list_worktrees_rejects_non_regular_head_without_echoing_targets() {
    let (tmp, repo_dir, common_dir) = init_worktree_metadata_repo(&[
        ("b-head-sym", "wt-head-sym"),
        ("b-head-dir", "wt-head-dir"),
        ("b-head-fifo", "wt-head-fifo"),
    ]);
    let worktrees_dir = common_dir.join("worktrees");

    let secret_head = tmp.path().join("secret-head.txt");
    let canary_head = "CANARY_SECRET_HEAD_4b1d";
    fs::write(&secret_head, format!("ref: refs/heads/{canary_head}\n")).unwrap();

    let admin_head_sym = worktrees_dir.join("wt-head-sym");
    fs::remove_file(admin_head_sym.join("HEAD")).unwrap();
    symlink(&secret_head, admin_head_sym.join("HEAD")).unwrap();

    let admin_head_dir = worktrees_dir.join("wt-head-dir");
    fs::remove_file(admin_head_dir.join("HEAD")).unwrap();
    fs::create_dir(admin_head_dir.join("HEAD")).unwrap();

    let admin_head_fifo = worktrees_dir.join("wt-head-fifo");
    fs::remove_file(admin_head_fifo.join("HEAD")).unwrap();
    crate::common::make_fifo(&admin_head_fifo.join("HEAD"));

    let opened = open_default(&repo_dir);
    let list = list_worktrees(&opened).unwrap();
    assert_eq!(list.len(), 3);

    for name in ["wt-head-sym", "wt-head-dir", "wt-head-fifo"] {
        let wt = find_worktree(&list, name);
        let reason = wt
            .invalid_reason
            .as_deref()
            .unwrap_or_else(|| panic!("{name} must be marked invalid"));
        assert!(
            reason.contains("HEAD is not a regular file"),
            "{name}: unexpected reason: {reason}"
        );
    }

    assert_no_canary_leaks(&list, &[canary_head]);
}

#[test]
fn list_worktrees_rejects_non_regular_commondir() {
    let (tmp, repo_dir, common_dir) = init_worktree_metadata_repo(&[
        ("b-commondir-sym", "wt-commondir-sym"),
        ("b-commondir-dir", "wt-commondir-dir"),
        ("b-commondir-fifo", "wt-commondir-fifo"),
    ]);
    let worktrees_dir = common_dir.join("worktrees");

    let secret_commondir = tmp.path().join("secret-commondir.txt");
    fs::write(&secret_commondir, "../..\n").unwrap();

    let admin_commondir_sym = worktrees_dir.join("wt-commondir-sym");
    fs::remove_file(admin_commondir_sym.join("commondir")).unwrap();
    symlink(&secret_commondir, admin_commondir_sym.join("commondir")).unwrap();

    let admin_commondir_dir = worktrees_dir.join("wt-commondir-dir");
    fs::remove_file(admin_commondir_dir.join("commondir")).unwrap();
    fs::create_dir(admin_commondir_dir.join("commondir")).unwrap();

    let admin_commondir_fifo = worktrees_dir.join("wt-commondir-fifo");
    fs::remove_file(admin_commondir_fifo.join("commondir")).unwrap();
    crate::common::make_fifo(&admin_commondir_fifo.join("commondir"));

    let opened = open_default(&repo_dir);
    let list = list_worktrees(&opened).unwrap();
    assert_eq!(list.len(), 3);

    for name in ["wt-commondir-sym", "wt-commondir-dir", "wt-commondir-fifo"] {
        let wt = find_worktree(&list, name);
        let reason = wt
            .invalid_reason
            .as_deref()
            .unwrap_or_else(|| panic!("{name} must be marked invalid"));
        assert!(
            reason.contains("commondir is not a regular file"),
            "{name}: unexpected reason: {reason}"
        );
    }
}

#[test]
fn list_worktrees_rejects_symlinked_admin_dir_without_echoing_targets() {
    let (tmp, repo_dir, common_dir) = init_worktree_metadata_repo(&[]);
    let worktrees_dir = common_dir.join("worktrees");
    fs::create_dir_all(&worktrees_dir).unwrap();

    let outside_admin = tmp.path().join("outside-admin");
    fs::create_dir(&outside_admin).unwrap();
    let canary_admin = "CANARY_SYMLINK_ADMIN_3a9f";
    fs::write(
        outside_admin.join("gitdir"),
        format!("/{canary_admin}/.git\n"),
    )
    .unwrap();
    let admin_symlink = worktrees_dir.join("wt-admin-sym");
    symlink(&outside_admin, &admin_symlink).unwrap();

    let opened = open_default(&repo_dir);
    let list = list_worktrees(&opened).unwrap();
    assert_eq!(list.len(), 1);

    let wt = find_worktree(&list, "wt-admin-sym");
    assert_eq!(
        wt.path, admin_symlink,
        "wt-admin-sym should fall back to admin path, not untrusted file bytes"
    );
    assert!(
        wt.invalid_reason.is_some(),
        "wt-admin-sym must be marked invalid"
    );

    assert_no_canary_leaks(&list, &[canary_admin]);
}

#[test]
fn add_attached_worktree_rejects_symlinked_common_head_without_echoing_target() {
    let (tmp, repo_dir, common_dir) = init_worktree_metadata_repo(&[]);
    let secret_head = tmp.path().join("secret-head.txt");
    let canary_head = "CANARY_SECRET_HEAD_4b1d";
    fs::write(&secret_head, format!("ref: refs/heads/{canary_head}\n")).unwrap();

    // read_symbolic_head_branch (invoked via add_attached_worktree -> find_branch_checkout)
    // must reject a symlinked <common_dir>/HEAD without following it.
    run_git(&repo_dir, &["branch", "b-attached"]);
    let env = clean_env(tmp.path());
    let opened_for_attach = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    fs::remove_file(common_dir.join("HEAD")).unwrap();
    symlink(&secret_head, common_dir.join("HEAD")).unwrap();
    let attach_dest = tmp.path().join("wt-attached");
    let attach_err = add_attached_worktree(
        &opened_for_attach,
        &env,
        "wt-attached",
        &attach_dest,
        "refs/heads/b-attached",
    )
    .unwrap_err();
    assert!(
        attach_err.contains("not a regular file"),
        "expected symlinked HEAD refusal in add_attached_worktree, got: {attach_err}"
    );
    assert!(
        !attach_err.contains(canary_head),
        "add_attached_worktree must not echo symlinked HEAD contents: {attach_err}"
    );
}

#[test]
fn symlinked_gitdir_never_echoes_target_contents_in_bootstrap_merge_or_cleanup_errors() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "SEC", Some("main"), true);
    let env = clean_env(&home);

    create_task_record(&repo_dir, &env, "SEC", 1, "Security check", None);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    fs::write(wt1.join("work.txt"), "done\n").unwrap();
    run_git(&wt1, &["add", "work.txt"]);
    run_git(&wt1, &["commit", "-m", "work"]);

    // Register an additional linked worktree and replace its gitdir with a symlink to a secret file.
    let victim_wt = tmp.path().join("wt-victim");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "victim-branch",
            victim_wt.to_str().unwrap(),
        ],
    );
    let secret = tmp.path().join("secret-target.txt");
    let canary = "TOP_SECRET_TARGET_CONTENTS_6d4b";
    fs::write(&secret, format!("{canary}\n")).unwrap();

    let victim_admin = opened.common_dir.join("worktrees/wt-victim");
    fs::remove_file(victim_admin.join("gitdir")).unwrap();
    symlink(&secret, victim_admin.join("gitdir")).unwrap();

    // 1. Cleanup caller (`src/cli/workflow/cleanup.rs`) must fail closed without echoing secret.
    let (cleanup_code, cleanup_out, cleanup_err) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(cleanup_code, 0, "cleanup stderr: {cleanup_err}");
    assert!(
        cleanup_out.contains("invalid checkout") || cleanup_out.contains("invalid worktree"),
        "expected invalid checkout/worktree notice in cleanup output, got:\n{cleanup_out}"
    );
    assert!(
        cleanup_out.contains("wt-victim"),
        "expected victim admin directory name in cleanup output, got:\n{cleanup_out}"
    );
    assert!(
        !cleanup_out.contains(canary) && !cleanup_err.contains(canary),
        "cleanup leaked symlinked gitdir target contents!\nstdout:\n{cleanup_out}\nstderr:\n{cleanup_err}"
    );

    // 2. Merge caller (`src/cli/workflow/merge.rs`) must fail closed without echoing secret.
    let (merge_code, merge_out, merge_err) = invoke_cli(&repo_dir, &home, &["merge", "1"]);
    assert_ne!(merge_code, 0, "merge must fail closed on invalid worktree");
    assert!(
        merge_err.contains("invalid checkout"),
        "expected invalid checkout error in merge stderr, got:\n{merge_err}"
    );
    assert!(
        !merge_out.contains(canary) && !merge_err.contains(canary),
        "merge leaked symlinked gitdir target contents!\nstdout:\n{merge_out}\nstderr:\n{merge_err}"
    );

    // 3. Bootstrap caller (`src/store/bootstrap.rs`) when tasks checkout is absent must fail closed without echoing secret.
    let tasks_wt = TaskStore::location(&opened);
    run_git(
        &repo_dir,
        &["worktree", "remove", "--force", tasks_wt.to_str().unwrap()],
    );
    let opened_no_tasks = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let bootstrap_err = TaskStore::open(&opened_no_tasks, &env)
        .err()
        .expect("bootstrap must fail closed on invalid worktree");
    assert!(
        bootstrap_err.contains("inspect invalid worktree"),
        "expected bootstrap invalid worktree error, got: {bootstrap_err}"
    );
    assert!(
        !bootstrap_err.contains(canary),
        "bootstrap leaked symlinked gitdir target contents: {bootstrap_err}"
    );
}

#[test]
fn ensure_task_worktree_recovers_retained_branches_when_claim_records_stale_deleted_branch() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "REC", Some("main"), true);
    let env = clean_env(&home);

    // 1. Task 1 has a stale claim pointing at a deleted branch and a single live
    //    unmerged retained branch: ensure_task_worktree must reuse the retained
    //    branch rather than forking a fresh branch from main.
    create_task_record(&repo_dir, &env, "REC", 1, "Recover retained branch", None);
    let temp_wt1 = tmp.path().join("seed-wt-1");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/rec-1-live",
            temp_wt1.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(temp_wt1.join("unmerged.txt"), "keep this work\n").unwrap();
    run_git(&temp_wt1, &["add", "unmerged.txt"]);
    run_git(&temp_wt1, &["commit", "-m", "unmerged work on retained"]);
    let unmerged_tip = run_git(&temp_wt1, &["rev-parse", "HEAD"]).trim().to_owned();
    run_git(
        &repo_dir,
        &["worktree", "remove", temp_wt1.to_str().unwrap()],
    );

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: tmp
                .path()
                .join("deleted-wt-1")
                .to_string_lossy()
                .into_owned(),
            branch: "refs/heads/task/rec-1-deleted".to_string(),
            ..TaskSessionRecord::default()
        },
    )
    .unwrap();

    let store = TaskStore::open(&opened, &env).unwrap();
    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    let wt1_open = open_fail_closed(&wt1, &env, &OpenHooks::default()).unwrap();
    assert_eq!(
        read_head(&wt1_open).unwrap().branch.as_deref(),
        Some("refs/heads/task/rec-1-live"),
        "must recover the live unmerged retained branch despite stale claim"
    );
    assert_eq!(
        run_git(&wt1, &["rev-parse", "HEAD"]).trim(),
        unmerged_tip,
        "recovered worktree must preserve the unmerged commit"
    );
    assert_eq!(
        fs::read_to_string(wt1.join("unmerged.txt")).unwrap(),
        "keep this work\n"
    );
    let rec1_branches: Vec<String> = references_with_prefix(&opened, "refs/heads/task/rec-1")
        .unwrap()
        .into_keys()
        .collect();
    assert_eq!(
        rec1_branches,
        vec!["refs/heads/task/rec-1-live".to_string()],
        "must not fork a duplicate task branch"
    );
    run_git(&repo_dir, &["worktree", "remove", wt1.to_str().unwrap()]);

    // 2. Task 2 has a stale claim pointing at a deleted branch and multiple live
    //    retained branches with unmerged work: ensure_task_worktree must refuse
    //    with the ambiguity error instead of silently forking from main.
    create_task_record(&repo_dir, &env, "REC", 2, "Ambiguous retained", None);
    for suffix in ["alpha", "beta"] {
        let seed_wt = tmp.path().join(format!("seed-wt-2-{suffix}"));
        let branch = format!("task/rec-2-{suffix}");
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                &branch,
                seed_wt.to_str().unwrap(),
                "main",
            ],
        );
        fs::write(seed_wt.join(format!("{suffix}.txt")), format!("{suffix}\n")).unwrap();
        run_git(&seed_wt, &["add", "."]);
        run_git(&seed_wt, &["commit", "-m", &format!("work {suffix}")]);
        run_git(
            &repo_dir,
            &["worktree", "remove", seed_wt.to_str().unwrap()],
        );
    }
    write_task_session(
        &state_dir,
        2,
        &TaskSessionRecord {
            worktree: tmp
                .path()
                .join("deleted-wt-2")
                .to_string_lossy()
                .into_owned(),
            branch: "refs/heads/task/rec-2-deleted".to_string(),
            ..TaskSessionRecord::default()
        },
    )
    .unwrap();

    let opened2 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store2 = TaskStore::open(&opened2, &env).unwrap();
    let task2 = store2.read(2).unwrap();
    let err2 =
        ensure_task_worktree(&opened2, &env, &store2, &task2, None, &test_sig_env()).unwrap_err();
    assert!(
        err2.contains("multiple REC-2 branches without a checkout"),
        "expected ambiguity error for multiple unmerged retained branches, got: {err2}"
    );

    // 3. Task 3 has a stale claim and a single ALREADY-MERGED retained branch:
    //    ensure_task_worktree must still start fresh at current main.
    create_task_record(&repo_dir, &env, "REC", 3, "Merged retained", None);
    let main_v1 = run_git(&repo_dir, &["rev-parse", "main"]).trim().to_owned();
    run_git(&repo_dir, &["branch", "task/rec-3-old", &main_v1]);
    fs::write(repo_dir.join("main-v2.txt"), "v2\n").unwrap();
    run_git(&repo_dir, &["add", "main-v2.txt"]);
    run_git(&repo_dir, &["commit", "-m", "advance main"]);
    let main_v2 = run_git(&repo_dir, &["rev-parse", "main"]).trim().to_owned();

    write_task_session(
        &state_dir,
        3,
        &TaskSessionRecord {
            worktree: tmp
                .path()
                .join("deleted-wt-3")
                .to_string_lossy()
                .into_owned(),
            branch: "refs/heads/task/rec-3-deleted".to_string(),
            ..TaskSessionRecord::default()
        },
    )
    .unwrap();

    let opened3 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store3 = TaskStore::open(&opened3, &env).unwrap();
    let task3 = store3.read(3).unwrap();
    let wt3 = ensure_task_worktree(&opened3, &env, &store3, &task3, None, &test_sig_env()).unwrap();
    assert_eq!(
        run_git(&wt3, &["rev-parse", "HEAD"]).trim(),
        main_v2,
        "already-merged retained branch must start rerun at current main tip"
    );
    let wt3_open = open_fail_closed(&wt3, &env, &OpenHooks::default()).unwrap();
    assert_ne!(
        read_head(&wt3_open).unwrap().branch.as_deref(),
        Some("refs/heads/task/rec-3-old")
    );
}

struct DestinationRefLockFixture {
    // Drop `_held_merge_lock` before `tmp` so the lock file is released before TempDir cleanup.
    _held_merge_lock: StateLock,
    opened: OpenedRepository,
    env: DiscoveryEnv,
    repo_dir: PathBuf,
    home: PathBuf,
    state_dir: PathBuf,
    tmp: TempDir,
}

fn setup_destination_ref_lock_fixture() -> DestinationRefLockFixture {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "DST", Some("main"), true);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    // Hold merge.lock exclusively so any code path that drops errors and falls
    // through to deferred topic creation under merge.lock would block/timeout.
    let held_merge_lock = StateLock::try_exclusive(&state_dir.join("merge.lock")).unwrap();
    DestinationRefLockFixture {
        _held_merge_lock: held_merge_lock,
        opened,
        env,
        repo_dir,
        home,
        state_dir,
        tmp,
    }
}

#[test]
fn ensure_task_worktree_surfaces_corrupt_destination_ref_before_merge_lock() {
    let fix = setup_destination_ref_lock_fixture();

    // Corrupt loose destination ref (non-NotFound read error) fails immediately
    // for both fresh and non-fresh tasks WITHOUT waiting on merge.lock or
    // collapsing into "does not exist" / "is missing".
    let (code, _, err) = invoke_cli(
        &fix.repo_dir,
        &fix.home,
        &[
            "create",
            "Corrupt topic",
            "--topic",
            "topic/corrupt",
            "--body",
            "Body",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let corrupt_ref = fix.opened.common_dir.join("refs/heads/topic/corrupt");
    fs::create_dir_all(corrupt_ref.parent().unwrap()).unwrap();
    fs::write(&corrupt_ref, "not-a-valid-oid\n").unwrap();

    let opened_corrupt = open_fail_closed(&fix.repo_dir, &fix.env, &OpenHooks::default()).unwrap();
    let store_corrupt = TaskStore::open(&opened_corrupt, &fix.env).unwrap();
    let task1 = store_corrupt.read(1).unwrap();
    let err_fresh = ensure_task_worktree(
        &opened_corrupt,
        &fix.env,
        &store_corrupt,
        &task1,
        None,
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        err_fresh.contains("read local topic/corrupt:"),
        "expected immediate read error on fresh task, got: {err_fresh}"
    );
    assert!(
        !err_fresh.contains("is missing") && !err_fresh.contains("does not exist"),
        "must not collapse read error into missing branch message: {err_fresh}"
    );

    // Same corrupt ref with a recorded claim (fresh == false) must still surface the read error.
    write_task_session(
        &fix.state_dir,
        1,
        &TaskSessionRecord {
            worktree: fix
                .tmp
                .path()
                .join("deleted-wt-corrupt")
                .to_string_lossy()
                .into_owned(),
            branch: "refs/heads/task/dst-1-old".to_string(),
            ..TaskSessionRecord::default()
        },
    )
    .unwrap();
    let err_nonfresh = ensure_task_worktree(
        &opened_corrupt,
        &fix.env,
        &store_corrupt,
        &task1,
        None,
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        err_nonfresh.contains("read local topic/corrupt:"),
        "expected immediate read error on non-fresh task, got: {err_nonfresh}"
    );
    assert!(
        !err_nonfresh.contains("is missing"),
        "must not collapse non-fresh read error into missing topic message: {err_nonfresh}"
    );
}

#[test]
fn ensure_task_worktree_rejects_symbolic_destination_ref_before_merge_lock() {
    let fix = setup_destination_ref_lock_fixture();

    // Symbolic destination branch fails immediately before merge.lock.
    run_git(
        &fix.repo_dir,
        &["symbolic-ref", "refs/heads/topic/sym", "refs/heads/main"],
    );
    let (code, _, err) = invoke_cli(
        &fix.repo_dir,
        &fix.home,
        &[
            "create",
            "Symbolic topic",
            "--topic",
            "topic/sym",
            "--body",
            "Body",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let opened_sym = open_fail_closed(&fix.repo_dir, &fix.env, &OpenHooks::default()).unwrap();
    let store_sym = TaskStore::open(&opened_sym, &fix.env).unwrap();
    let task1 = store_sym.read(1).unwrap();
    let err_sym = ensure_task_worktree(
        &opened_sym,
        &fix.env,
        &store_sym,
        &task1,
        None,
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        err_sym.contains("must not be symbolic"),
        "expected symbolic target branch refusal, got: {err_sym}"
    );
}

#[test]
fn ensure_task_worktree_surfaces_destination_ref_casing_mismatch_before_merge_lock() {
    let fix = setup_destination_ref_lock_fixture();

    // On case-insensitive filesystems (e.g. macOS APFS), a casing mismatch
    // against an existing loose branch must surface immediately before
    // merge.lock for fresh topics, non-fresh topics, and default_target_branch.
    if !is_case_insensitive_fs(&fix.opened.common_dir) {
        return;
    }

    run_git(&fix.repo_dir, &["branch", "feature/export", "main"]);
    let feature_tip_before = run_git(&fix.repo_dir, &["rev-parse", "refs/heads/feature/export"])
        .trim()
        .to_owned();

    // Fresh task with wrong-cased custom topic `Feature/export`.
    let (code, _, err) = invoke_cli(
        &fix.repo_dir,
        &fix.home,
        &[
            "create",
            "Wrong case topic",
            "--topic",
            "Feature/export",
            "--body",
            "Body",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let opened_case = open_fail_closed(&fix.repo_dir, &fix.env, &OpenHooks::default()).unwrap();
    let store_case = TaskStore::open(&opened_case, &fix.env).unwrap();
    let task1 = store_case.read(1).unwrap();
    let err_fresh_case = ensure_task_worktree(
        &opened_case,
        &fix.env,
        &store_case,
        &task1,
        None,
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        err_fresh_case.contains(
            "local branch \"Feature/export\" changed or does not match the exact branch name"
        ),
        "expected immediate casing mismatch error for fresh topic, got: {err_fresh_case}"
    );

    // Non-fresh task with wrong-cased custom topic `Feature/export`.
    write_task_session(
        &fix.state_dir,
        1,
        &TaskSessionRecord {
            worktree: fix
                .tmp
                .path()
                .join("deleted-wt-case")
                .to_string_lossy()
                .into_owned(),
            branch: "refs/heads/task/dst-1-old".to_string(),
            ..TaskSessionRecord::default()
        },
    )
    .unwrap();
    let err_nonfresh_case = ensure_task_worktree(
        &opened_case,
        &fix.env,
        &store_case,
        &task1,
        None,
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        err_nonfresh_case.contains(
            "local branch \"Feature/export\" changed or does not match the exact branch name"
        ),
        "expected immediate casing mismatch error for non-fresh topic, got: {err_nonfresh_case}"
    );

    // Default target branch configured as `Develop`, absent when
    // `TaskStore::open` runs, with wrong-cased `develop` created
    // before `ensure_task_worktree` resolves the destination.
    let tasks_dir = fix.repo_dir.join("tasks");
    fs::write(
        tasks_dir.join(".tasks.yml"),
        "prefix: DST\ndefault_target_branch: Develop\n",
    )
    .unwrap();
    run_git(&tasks_dir, &["add", ".tasks.yml"]);
    run_git(
        &tasks_dir,
        &["commit", "-m", "set default_target_branch Develop"],
    );
    create_task_record(
        &fix.repo_dir,
        &fix.env,
        "DST",
        2,
        "Wrong case default",
        None,
    );

    let opened_def = open_fail_closed(&fix.repo_dir, &fix.env, &OpenHooks::default()).unwrap();
    let store_def = TaskStore::open(&opened_def, &fix.env).unwrap();
    let task2 = store_def.read(2).unwrap();
    run_git(&fix.repo_dir, &["branch", "develop", "main"]);
    let err_def_case = ensure_task_worktree(
        &opened_def,
        &fix.env,
        &store_def,
        &task2,
        None,
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        err_def_case
            .contains("local branch \"Develop\" changed or does not match the exact branch name"),
        "expected casing mismatch error for default target branch, got: {err_def_case}"
    );
    assert!(
        !err_def_case.contains("does not exist"),
        "must not collapse casing mismatch into 'does not exist': {err_def_case}"
    );

    assert_eq!(
        run_git(&fix.repo_dir, &["rev-parse", "refs/heads/feature/export"]).trim(),
        feature_tip_before,
        "existing loose branch must remain untouched"
    );
}

#[test]
fn ensure_task_worktree_rejects_reserved_topic_destinations() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "DST", Some("main"), true);
    let env = clean_env(&home);

    // Default `task_branch_prefix` ("task/"): reject topics under `task/` and `task` itself.
    create_task_record(
        &repo_dir,
        &env,
        "DST",
        1,
        "Reserved namespace",
        Some("task/foo"),
    );
    create_task_record(&repo_dir, &env, "DST", 2, "Reserved prefix", Some("task"));

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    let task1 = store.read(1).unwrap();
    let err1 =
        ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap_err();
    assert!(
        err1.contains(r#"DST-1: topic "task/foo" is in the reserved task/ branch namespace"#),
        "expected reserved task/ namespace error, got: {err1}"
    );
    assert!(reference_exact(&opened, "refs/heads/task/foo").is_err());
    assert!(reference_exact(&opened, "refs/heads/task/dst-1").is_err());
    assert!(!planned_worktree_parent(&opened).exists());

    // Even when an existing custom worktree path is passed, validation runs at the boundary.
    let existing_custom = tmp.path().join("existing-custom");
    fs::create_dir(&existing_custom).unwrap();
    let err_custom = ensure_task_worktree(
        &opened,
        &env,
        &store,
        &task1,
        Some(&existing_custom),
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        err_custom.contains(r#"DST-1: topic "task/foo" is in the reserved task/ branch namespace"#),
        "expected reserved task/ namespace error for existing custom worktree, got: {err_custom}"
    );

    let task2 = store.read(2).unwrap();
    let err2 =
        ensure_task_worktree(&opened, &env, &store, &task2, None, &test_sig_env()).unwrap_err();
    assert!(
        err2.contains(r#"DST-2: topic "task" conflicts with the reserved task/ branch namespace"#),
        "expected reserved task prefix conflict error, got: {err2}"
    );
    assert!(reference_exact(&opened, "refs/heads/task").is_err());
    assert!(reference_exact(&opened, "refs/heads/task/dst-2").is_err());
    assert!(!planned_worktree_parent(&opened).exists());

    // Custom `task_branch_prefix` ("Greg-Hurrell/"): reject matching task branch pattern and bare prefix.
    let tmp_custom = TempDir::new().unwrap();
    let (custom_repo, custom_home) = init_tasks_repo(&tmp_custom, "FOO");
    let custom_tasks_dir = custom_repo.join("tasks");
    fs::write(
        custom_tasks_dir.join(".tasks.yml"),
        "prefix: FOO\ntask_branch_prefix: Greg-Hurrell\n",
    )
    .unwrap();
    run_git(&custom_tasks_dir, &["add", ".tasks.yml"]);
    run_git(
        &custom_tasks_dir,
        &["commit", "-m", "configure task_branch_prefix"],
    );
    let custom_env = clean_env(&custom_home);
    create_task_record(
        &custom_repo,
        &custom_env,
        "FOO",
        1,
        "Reserved custom pattern",
        Some("greg-hurrell/foo-1"),
    );
    create_task_record(
        &custom_repo,
        &custom_env,
        "FOO",
        2,
        "Reserved custom prefix",
        Some("greg-hurrell"),
    );

    let opened_custom = open_fail_closed(&custom_repo, &custom_env, &OpenHooks::default()).unwrap();
    let store_custom = TaskStore::open(&opened_custom, &custom_env).unwrap();

    let ctask1 = store_custom.read(1).unwrap();
    let cerr1 = ensure_task_worktree(
        &opened_custom,
        &custom_env,
        &store_custom,
        &ctask1,
        None,
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        cerr1.contains(
            r#"FOO-1: topic "greg-hurrell/foo-1" conflicts with reserved task branch pattern under "Greg-Hurrell/""#
        ),
        "expected reserved task branch pattern error, got: {cerr1}"
    );
    assert!(reference_exact(&opened_custom, "refs/heads/greg-hurrell/foo-1").is_err());

    let ctask2 = store_custom.read(2).unwrap();
    let cerr2 = ensure_task_worktree(
        &opened_custom,
        &custom_env,
        &store_custom,
        &ctask2,
        None,
        &test_sig_env(),
    )
    .unwrap_err();
    assert!(
        cerr2.contains(
            r#"FOO-2: topic "greg-hurrell" conflicts with configured task_branch_prefix "Greg-Hurrell/""#
        ),
        "expected configured task_branch_prefix conflict error, got: {cerr2}"
    );
    assert!(reference_exact(&opened_custom, "refs/heads/greg-hurrell").is_err());
    assert!(!planned_worktree_parent(&opened_custom).exists());
}

fn init_preflight_repo() -> (TempDir, PathBuf, gix::ObjectId, OpenedRepository) {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    run_git(&repo_dir, &["config", "core.autocrlf", "false"]);
    let base_tip = commit_files(&repo_dir, &[("init.txt", "init\n")], "init");
    let opened = open_default(&repo_dir);
    (tmp, repo_dir, base_tip, opened)
}

fn local_config_record(key: &str, value: &str) -> ConfigRecord {
    ConfigRecord {
        key: key.to_string(),
        value: Some(value.to_string()),
        origin: None,
        scope: ConfigScope::Local,
    }
}

/// Build a raw tree object with explicit entries (allowing a missing blob OID
/// to prove whether preflight opens the blob in the ODB or skips it).
fn write_raw_tree(repo: &gix::Repository, entries: Vec<TreeEntryObj>) -> gix::ObjectId {
    let tree = gix::objs::Tree { entries };
    let mut raw = Vec::new();
    gix::objs::WriteTo::write_to(&tree, &mut raw).unwrap();
    ObjWrite::write_buf(repo, gix::objs::Kind::Tree, &raw).unwrap()
}

fn missing_blob_oid() -> gix::ObjectId {
    gix::ObjectId::from_hex(b"2222222222222222222222222222222222222222").unwrap()
}

#[test]
fn preflight_worktree_tree_skips_plain_blobs_when_safecrlf_not_fail() {
    let (_tmp, _repo_dir, _base_tip, opened) = init_preflight_repo();

    // Plain tree with text/eol attributes (no working-tree-encoding) and safecrlf != Fail:
    // preflight MUST NOT call repo.find_blob for plain.txt!
    let plain_attrs_blob = opened
        .repo
        .write_blob(b"*.txt text eol=crlf !working-tree-encoding\n")
        .unwrap()
        .detach();
    let plain_missing_tree = write_raw_tree(
        &opened.repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: ".gitattributes".into(),
                oid: plain_attrs_blob,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "plain.txt".into(),
                oid: missing_blob_oid(),
            },
        ],
    );

    preflight_worktree_tree(
        &opened.repo,
        &[local_config_record("core.safecrlf", "false")],
        plain_missing_tree,
    )
    .expect("preflight should skip find_blob/convert_to_worktree for plain entries");
    preflight_worktree_tree(
        &opened.repo,
        &[local_config_record("core.safecrlf", "warn")],
        plain_missing_tree,
    )
    .expect("preflight should skip find_blob/convert_to_worktree when safecrlf=warn");
}

#[test]
fn preflight_worktree_tree_checks_blobs_for_safecrlf_true_and_rejects_invalid_safecrlf() {
    let (tmp, repo_dir, base_tip, opened) = init_preflight_repo();

    let plain_attrs_blob = opened
        .repo
        .write_blob(b"*.txt text eol=crlf !working-tree-encoding\n")
        .unwrap()
        .detach();
    let plain_missing_tree = write_raw_tree(
        &opened.repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: ".gitattributes".into(),
                oid: plain_attrs_blob,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "plain.txt".into(),
                oid: missing_blob_oid(),
            },
        ],
    );

    // When core.safecrlf=true (CrlfRoundTripCheck::Fail), preflight MUST inspect blobs.
    let safecrlf_err = preflight_worktree_tree(
        &opened.repo,
        &[local_config_record("core.safecrlf", "true")],
        plain_missing_tree,
    )
    .unwrap_err();
    assert!(
        safecrlf_err.contains("read blob for 'plain.txt'"),
        "expected safecrlf=true to read blob in preflight, got: {safecrlf_err}"
    );

    // Invalid core.safecrlf is rejected before touching disk.
    let good_sig = ActorSignature {
        name: "Actor".into(),
        email: "a@example.invalid".into(),
        unix_seconds: 1700000000,
        offset_minutes: 0,
    };
    let bad_safecrlf_env = env_with_counted(&[("core.safecrlf", "bogus")]);
    let opened_bad_safecrlf =
        open_fail_closed(&repo_dir, &bad_safecrlf_env, &OpenHooks::default()).unwrap();
    let bad_safecrlf_dest = tmp.path().join("wt-bad-safecrlf");
    let bad_safecrlf_err = add_detached_worktree_with_committer(
        &opened_bad_safecrlf,
        &bad_safecrlf_env,
        "wt-bad-safecrlf",
        &bad_safecrlf_dest,
        base_tip,
        &good_sig,
        None,
    )
    .unwrap_err();
    assert!(
        bad_safecrlf_err.contains("invalid core.safecrlf configuration"),
        "expected invalid core.safecrlf rejection, got: {bad_safecrlf_err}"
    );
    assert!(!bad_safecrlf_dest.exists());
}

#[test]
fn preflight_worktree_tree_rejects_external_smudge_filter_without_reading_blob() {
    let (_tmp, _repo_dir, _base_tip, opened) = init_preflight_repo();

    // External smudge filter is still refused on all entries (even without reading blob).
    let filter_attrs_blob = opened
        .repo
        .write_blob(b"*.txt filter=ext\n")
        .unwrap()
        .detach();
    let filter_missing_tree = write_raw_tree(
        &opened.repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: ".gitattributes".into(),
                oid: filter_attrs_blob,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "plain.txt".into(),
                oid: missing_blob_oid(),
            },
        ],
    );
    let filter_err = preflight_worktree_tree(
        &opened.repo,
        &[local_config_record("filter.ext.smudge", "cat")],
        filter_missing_tree,
    )
    .unwrap_err();
    assert!(
        filter_err.contains("external filter"),
        "expected external filter refusal, got: {filter_err}"
    );
}

#[test]
fn preflight_worktree_tree_rejects_working_tree_encoding_errors_before_touching_disk() {
    let (tmp, repo_dir, base_tip, opened) = init_preflight_repo();
    let good_sig = ActorSignature {
        name: "Actor".into(),
        email: "a@example.invalid".into(),
        unix_seconds: 1700000000,
        offset_minutes: 0,
    };

    // working-tree-encoding errors (unencodable UTF-8 payload, boolean set,
    // and boolean unset) are all rejected in preflight BEFORE touching disk.
    let invalid_utf8_blob = opened.repo.write_blob(b"\xff\xfe\xfd").unwrap().detach();
    let utf16_attrs_blob = opened
        .repo
        .write_blob(b"*.txt working-tree-encoding=UTF-16LE-BOM\n")
        .unwrap()
        .detach();
    let unencodable_tree = write_raw_tree(
        &opened.repo,
        vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: ".gitattributes".into(),
                oid: utf16_attrs_blob,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "bad.txt".into(),
                oid: invalid_utf8_blob,
            },
        ],
    );
    let unencodable_commit = opened
        .repo
        .write_object(gix::objs::Commit {
            tree: unencodable_tree,
            parents: vec![base_tip].into(),
            author: gix::actor::Signature {
                name: "Actor".into(),
                email: "a@example.invalid".into(),
                time: gix::date::Time::new(1700000010, 0),
            },
            committer: gix::actor::Signature {
                name: "Actor".into(),
                email: "a@example.invalid".into(),
                time: gix::date::Time::new(1700000010, 0),
            },
            encoding: None,
            message: "unencodable\n".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();

    let bool_set_commit = commit_tree_plumbing(
        &repo_dir,
        Some(base_tip),
        &[
            (".gitattributes", "*.txt working-tree-encoding\n"),
            ("bad.txt", "hello\n"),
        ],
        "bool-set-encoding",
    );
    let bool_unset_commit = commit_tree_plumbing(
        &repo_dir,
        Some(base_tip),
        &[
            (".gitattributes", "*.txt -working-tree-encoding\n"),
            ("bad.txt", "hello\n"),
        ],
        "bool-unset-encoding",
    );

    for (label, commit_id) in [
        ("unencodable", unencodable_commit),
        ("bool-set", bool_set_commit),
        ("bool-unset", bool_unset_commit),
    ] {
        let dest = tmp.path().join(format!("wt-{label}"));
        let err = add_detached_worktree_with_committer(
            &opened,
            &clean_env_minimal(),
            &format!("wt-{label}"),
            &dest,
            commit_id,
            &good_sig,
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("encoding/filter preflight failed"),
            "{label}: expected preflight encoding error, got: {err}"
        );
        assert!(
            !dest.exists(),
            "{label}: preflight failure must not create destination directory"
        );
        assert!(
            !opened
                .common_dir
                .join("worktrees")
                .join(format!("wt-{label}"))
                .exists(),
            "{label}: preflight failure must not create worktree admin directory"
        );
    }
}

#[test]
fn materialized_worktree_populates_index_stats_and_preserves_racy_git_protection() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    run_git(&repo_dir, &["config", "core.autocrlf", "false"]);
    run_git(&repo_dir, &["config", "core.filemode", "true"]);

    fs::create_dir_all(repo_dir.join("scripts")).unwrap();
    fs::write(repo_dir.join("hello.txt"), "hello\n").unwrap();
    fs::write(repo_dir.join("empty.txt"), "").unwrap();
    fs::write(repo_dir.join("scripts/run.sh"), "#!/bin/sh\necho ok\n").unwrap();
    fs::set_permissions(
        repo_dir.join("scripts/run.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    symlink("hello.txt", repo_dir.join("link.txt")).unwrap();
    run_git(
        &repo_dir,
        &[
            "add",
            "hello.txt",
            "empty.txt",
            "scripts/run.sh",
            "link.txt",
        ],
    );
    run_git(&repo_dir, &["commit", "-m", "init files"]);
    run_git(&repo_dir, &["branch", "wt-branch"]);
    run_git(&repo_dir, &["branch", "wt-nosymlinks"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let head_commit = opened.repo.head_commit().unwrap().id;
    let good_sig = ActorSignature {
        name: "Actor".into(),
        email: "a@example.invalid".into(),
        unix_seconds: 1700000000,
        offset_minutes: 0,
    };

    let assert_stat_matches_disk = |wt: &std::path::Path, rel: &str| {
        let wt_opened = open_fail_closed(wt, &env, &OpenHooks::default()).unwrap();
        let index = wt_opened.repo.open_index().unwrap();
        let entry = index
            .entry_by_path(rel.into())
            .unwrap_or_else(|| panic!("missing index entry for {rel}"));
        assert_ne!(
            entry.stat,
            gix::index::entry::Stat::default(),
            "expected populated non-zero index stat for {rel}"
        );
        let disk = fs::symlink_metadata(wt.join(rel)).unwrap();
        assert_eq!(
            entry.stat.mtime.secs,
            disk.mtime() as u32,
            "{rel} mtime.secs"
        );
        assert_eq!(
            entry.stat.mtime.nsecs,
            disk.mtime_nsec() as u32,
            "{rel} mtime.nsecs"
        );
        assert_eq!(
            entry.stat.ctime.secs,
            disk.ctime() as u32,
            "{rel} ctime.secs"
        );
        assert_eq!(
            entry.stat.ctime.nsecs,
            disk.ctime_nsec() as u32,
            "{rel} ctime.nsecs"
        );
        assert_eq!(entry.stat.dev, disk.dev() as u32, "{rel} dev");
        assert_eq!(entry.stat.ino, disk.ino() as u32, "{rel} ino");
        assert_eq!(entry.stat.uid, disk.uid(), "{rel} uid");
        assert_eq!(entry.stat.gid, disk.gid(), "{rel} gid");
        assert_eq!(entry.stat.size, disk.len() as u32, "{rel} size");
    };

    // 1. Attached worktree populates index stats for regular, empty, and executable files.
    let wt_attached = tmp.path().join("wt-attached");
    add_attached_worktree(
        &opened,
        &env,
        "wt-attached",
        &wt_attached,
        "refs/heads/wt-branch",
    )
    .unwrap();
    for rel in ["hello.txt", "empty.txt", "scripts/run.sh"] {
        assert_stat_matches_disk(&wt_attached, rel);
    }
    let wt_attached_opened = open_fail_closed(&wt_attached, &env, &OpenHooks::default()).unwrap();
    let (clean_attached, _) = status_and_index_audit(&wt_attached_opened, false, None).unwrap();
    assert!(
        clean_attached.is_empty(),
        "expected clean attached worktree status, got: {clean_attached:?}"
    );
    assert_eq!(run_git(&wt_attached, &["status", "--porcelain"]).trim(), "");

    // 2. Detached worktree populates index stats AND preserves racy-git protection:
    //    an immediate same-second, same-size overwrite MUST still be detected as modified!
    let wt_detached = tmp.path().join("wt-detached");
    add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-detached",
        &wt_detached,
        head_commit,
        &good_sig,
        None,
    )
    .unwrap();
    for rel in ["hello.txt", "empty.txt", "scripts/run.sh"] {
        assert_stat_matches_disk(&wt_detached, rel);
    }
    let wt_detached_opened = open_fail_closed(&wt_detached, &env, &OpenHooks::default()).unwrap();
    let (clean_detached, _) = status_and_index_audit(&wt_detached_opened, false, None).unwrap();
    assert!(
        clean_detached.is_empty(),
        "expected clean detached worktree status, got: {clean_detached:?}"
    );

    // Same-length immediate rewrite right after materialization (racy-git window).
    fs::write(wt_detached.join("hello.txt"), "HELLO\n").unwrap();
    let (dirty_detached, _) = status_and_index_audit(&wt_detached_opened, false, None).unwrap();
    assert_eq!(
        dirty_detached.len(),
        1,
        "expected same-second same-size edit to be detected via racy-git, got: {dirty_detached:?}"
    );
    assert_eq!(dirty_detached[0].path, "hello.txt");
    assert_ne!(dirty_detached[0].status & STATUS_WT_MODIFIED, 0);

    // 3. core.symlinks=false writes symlink blobs as regular files and populates their stats too.
    run_git(&repo_dir, &["config", "core.symlinks", "false"]);
    let opened_nosym = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let wt_nosym = tmp.path().join("wt-nosym");
    add_attached_worktree(
        &opened_nosym,
        &env,
        "wt-nosym",
        &wt_nosym,
        "refs/heads/wt-nosymlinks",
    )
    .unwrap();
    assert_stat_matches_disk(&wt_nosym, "link.txt");
    let wt_nosym_opened = open_fail_closed(&wt_nosym, &env, &OpenHooks::default()).unwrap();
    let (clean_nosym, _) = status_and_index_audit(&wt_nosym_opened, false, None).unwrap();
    assert!(
        clean_nosym.is_empty(),
        "expected clean core.symlinks=false worktree status, got: {clean_nosym:?}"
    );
}

#[test]
fn add_worktree_rejects_symlinked_and_non_directory_common_worktrees_dir() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let tip = commit_files(&repo_dir, &[("hello.txt", "hello\n")], "init");
    run_git(&repo_dir, &["branch", "wt-branch"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let worktrees_dir = opened.common_dir.join("worktrees");
    assert!(!worktrees_dir.exists());

    let outside = tmp.path().join("outside-worktrees");
    fs::create_dir(&outside).unwrap();
    let good_sig = ActorSignature {
        name: "Actor".into(),
        email: "a@example.invalid".into(),
        unix_seconds: 1700000000,
        offset_minutes: 0,
    };

    for kind in ["symlink-dir", "dangling-symlink", "regular-file"] {
        match kind {
            "symlink-dir" => symlink(&outside, &worktrees_dir).unwrap(),
            "dangling-symlink" => {
                symlink(tmp.path().join("nonexistent-target"), &worktrees_dir).unwrap()
            }
            "regular-file" => fs::write(&worktrees_dir, b"not-a-dir").unwrap(),
            _ => unreachable!(),
        }

        let before = snapshot_tree(&[&repo_dir]);

        // 1. add_detached_worktree_with_committer must refuse BEFORE invoking prepare_parent
        //    or creating abs_dest, and must never write admin files into `outside`.
        let mut prepared = false;
        let detached_dest = tmp.path().join(format!("parent-{kind}/detached"));
        let mut prep = || -> Result<(), String> {
            prepared = true;
            fs::create_dir_all(detached_dest.parent().unwrap()).map_err(|e| e.to_string())
        };
        let detached_err = add_detached_worktree_with_committer(
            &opened,
            &env,
            "wt-detached",
            &detached_dest,
            tip,
            &good_sig,
            Some(&mut prep),
        )
        .unwrap_err();
        assert!(
            detached_err.contains("not a real directory"),
            "{kind}: expected detached refusal, got: {detached_err}"
        );
        assert!(
            !prepared,
            "{kind}: prepare_parent must not run when <common_dir>/worktrees is invalid"
        );
        assert!(
            !detached_dest.exists() && !detached_dest.parent().unwrap().exists(),
            "{kind}: detached destination or parent must not be created"
        );
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "{kind}: outside symlink target must remain untouched after detached refusal"
        );
        assert_eq!(
            before,
            snapshot_tree(&[&repo_dir]),
            "{kind}: detached refusal must not mutate repo"
        );

        // 2. add_attached_worktree must also refuse BEFORE creating abs_dest or writing outside.
        let attached_dest = tmp.path().join(format!("attached-{kind}"));
        let attached_err = add_attached_worktree(
            &opened,
            &env,
            "wt-attached",
            &attached_dest,
            "refs/heads/wt-branch",
        )
        .unwrap_err();
        assert!(
            attached_err.contains("not a real directory"),
            "{kind}: expected attached refusal, got: {attached_err}"
        );
        assert!(
            !attached_dest.exists(),
            "{kind}: attached destination must not be created"
        );
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "{kind}: outside symlink target must remain untouched after attached refusal"
        );
        assert_eq!(
            before,
            snapshot_tree(&[&repo_dir]),
            "{kind}: attached refusal must not mutate repo"
        );

        fs::remove_file(&worktrees_dir).unwrap();
    }

    // 3. Race/mutation during prepare_parent: if <common_dir>/worktrees is absent at admission
    //    and replaced by a symlink before directory creation, ensure_worktrees_parent_dir still
    //    rejects it before creating abs_dest or writing any admin files outside <common_dir>.
    let race_dest = tmp.path().join("race-parent/detached");
    let mut race_prep = || -> Result<(), String> {
        fs::create_dir_all(race_dest.parent().unwrap()).map_err(|e| e.to_string())?;
        symlink(&outside, &worktrees_dir).map_err(|e| e.to_string())
    };
    let race_err = add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-race",
        &race_dest,
        tip,
        &good_sig,
        Some(&mut race_prep),
    )
    .unwrap_err();
    assert!(
        race_err.contains("not a real directory"),
        "expected race symlink refusal, got: {race_err}"
    );
    assert!(
        !race_dest.exists(),
        "race symlink refusal must fail before creating abs_dest"
    );
    assert!(
        fs::read_dir(&outside).unwrap().next().is_none(),
        "outside symlink target must remain empty on race symlink refusal"
    );
}

#[test]
fn add_worktree_rejects_fifo_common_worktrees_and_symlink_registration_collisions() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let tip = commit_files(&repo_dir, &[("hello.txt", "hello\n")], "init");
    run_git(&repo_dir, &["branch", "wt-branch"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let worktrees_dir = opened.common_dir.join("worktrees");
    let good_sig = ActorSignature {
        name: "Actor".into(),
        email: "a@example.invalid".into(),
        unix_seconds: 1700000000,
        offset_minutes: 0,
    };

    // 1. FIFO at `<common_dir>/worktrees` must fail closed without blocking.
    crate::common::make_fifo(&worktrees_dir);
    let before_fifo = snapshot_tree(&[&repo_dir]);
    let mut prepared = false;
    let fifo_detached_dest = tmp.path().join("fifo-parent/detached");
    let mut prep = || -> Result<(), String> {
        prepared = true;
        fs::create_dir_all(fifo_detached_dest.parent().unwrap()).map_err(|e| e.to_string())
    };
    let detached_fifo_err = add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-fifo-detached",
        &fifo_detached_dest,
        tip,
        &good_sig,
        Some(&mut prep),
    )
    .unwrap_err();
    assert!(
        detached_fifo_err.contains("not a real directory"),
        "expected FIFO detached refusal, got: {detached_fifo_err}"
    );
    assert!(!prepared, "prepare_parent must not run on FIFO refusal");
    assert!(!fifo_detached_dest.exists());

    let fifo_attached_dest = tmp.path().join("fifo-attached");
    let attached_fifo_err = add_attached_worktree(
        &opened,
        &env,
        "wt-fifo-attached",
        &fifo_attached_dest,
        "refs/heads/wt-branch",
    )
    .unwrap_err();
    assert!(
        attached_fifo_err.contains("not a real directory"),
        "expected FIFO attached refusal, got: {attached_fifo_err}"
    );
    assert!(!fifo_attached_dest.exists());
    assert_eq!(before_fifo, snapshot_tree(&[&repo_dir]));
    fs::remove_file(&worktrees_dir).unwrap();

    // 2. Pre-existing symlink or non-directory at `<common_dir>/worktrees/<name>`
    //    must be rejected via `fstatat(AT_SYMLINK_NOFOLLOW)` before `prepare_parent`.
    fs::create_dir(&worktrees_dir).unwrap();
    let outside = tmp.path().join("outside-reg");
    fs::create_dir(&outside).unwrap();

    for kind in ["symlink-dir", "dangling-symlink", "regular-file"] {
        let name = format!("wt-existing-{kind}");
        let reg_entry = worktrees_dir.join(&name);
        match kind {
            "symlink-dir" => symlink(&outside, &reg_entry).unwrap(),
            "dangling-symlink" => {
                symlink(tmp.path().join("missing-reg-target"), &reg_entry).unwrap()
            }
            "regular-file" => fs::write(&reg_entry, b"occupied").unwrap(),
            _ => unreachable!(),
        }

        let mut prepared = false;
        let detached_dest = tmp.path().join(format!("reg-parent-{kind}/detached"));
        let mut prep = || -> Result<(), String> {
            prepared = true;
            fs::create_dir_all(detached_dest.parent().unwrap()).map_err(|e| e.to_string())
        };
        let detached_err = add_detached_worktree_with_committer(
            &opened,
            &env,
            &name,
            &detached_dest,
            tip,
            &good_sig,
            Some(&mut prep),
        )
        .unwrap_err();
        assert!(
            detached_err.contains("worktree registration already exists"),
            "{kind}: expected detached registration collision, got: {detached_err}"
        );
        assert!(
            !prepared,
            "{kind}: prepare_parent must not run when registration already exists"
        );
        assert!(!detached_dest.exists());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());

        let attached_dest = tmp.path().join(format!("reg-attached-{kind}"));
        let attached_err =
            add_attached_worktree(&opened, &env, &name, &attached_dest, "refs/heads/wt-branch")
                .unwrap_err();
        assert!(
            attached_err.contains("worktree registration already exists"),
            "{kind}: expected attached registration collision, got: {attached_err}"
        );
        assert!(!attached_dest.exists());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());

        fs::remove_file(&reg_entry).unwrap();
    }
}

#[test]
fn add_detached_worktree_rejects_existing_worktrees_dir_swapped_or_collided_in_prepare_parent() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let tip = commit_files(&repo_dir, &[("hello.txt", "hello\n")], "init");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let worktrees_dir = opened.common_dir.join("worktrees");
    let outside = tmp.path().join("outside-swap");
    fs::create_dir(&outside).unwrap();
    let good_sig = ActorSignature {
        name: "Actor".into(),
        email: "a@example.invalid".into(),
        unix_seconds: 1700000000,
        offset_minutes: 0,
    };

    // 1. `<common_dir>/worktrees` exists as a real dir at admission, then is swapped to a
    //    symlink (or regular file) during `prepare_parent`.
    for swap_kind in ["symlink", "regular-file"] {
        fs::create_dir(&worktrees_dir).unwrap();
        let dest = tmp.path().join(format!("swap-{swap_kind}/detached"));
        let mut prep = || -> Result<(), String> {
            fs::create_dir_all(dest.parent().unwrap()).map_err(|e| e.to_string())?;
            fs::remove_dir(&worktrees_dir).map_err(|e| e.to_string())?;
            if swap_kind == "symlink" {
                symlink(&outside, &worktrees_dir).map_err(|e| e.to_string())
            } else {
                fs::write(&worktrees_dir, b"not-a-dir").map_err(|e| e.to_string())
            }
        };
        let err = add_detached_worktree_with_committer(
            &opened,
            &env,
            "wt-swap",
            &dest,
            tip,
            &good_sig,
            Some(&mut prep),
        )
        .unwrap_err();
        assert!(
            err.contains("not a real directory"),
            "{swap_kind}: expected post-prepare refusal, got: {err}"
        );
        assert!(
            !dest.exists(),
            "{swap_kind}: refusal must happen before creating abs_dest"
        );
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "{swap_kind}: outside target must remain untouched"
        );
        fs::remove_file(&worktrees_dir).unwrap();
    }

    // 2. `<common_dir>/worktrees` stays a real dir, and a symlink is placed at
    //    `<common_dir>/worktrees/<name>` during `prepare_parent`: `mkdirat` must fail closed
    //    without following or deleting the symlink and without writing into `outside`.
    fs::create_dir(&worktrees_dir).unwrap();
    let race_admin = worktrees_dir.join("wt-admin-race");
    let race_dest = tmp.path().join("admin-race/detached");
    let mut admin_race_prep = || -> Result<(), String> {
        fs::create_dir_all(race_dest.parent().unwrap()).map_err(|e| e.to_string())?;
        symlink(&outside, &race_admin).map_err(|e| e.to_string())
    };
    let race_err = add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-admin-race",
        &race_dest,
        tip,
        &good_sig,
        Some(&mut admin_race_prep),
    )
    .unwrap_err();
    assert!(
        race_err.contains("detached worktree setup failed; inspect retained path"),
        "expected retained setup failure on wt_admin symlink race, got: {race_err}"
    );
    assert!(
        fs::symlink_metadata(&race_admin)
            .unwrap()
            .file_type()
            .is_symlink(),
        "colliding symlink at wt_admin must be preserved, never deleted or replaced"
    );
    assert!(
        fs::read_dir(&outside).unwrap().next().is_none(),
        "outside symlink target must remain empty when wt_admin races to a symlink"
    );
}

#[test]
fn add_attached_worktree_enforces_exact_ref_casing_and_rejects_symbolic_branch() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Worktree Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "worktree@example.invalid"],
    );
    fs::write(repo_dir.join("a.txt"), "hello\n").unwrap();
    run_git(&repo_dir, &["add", "a.txt"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);
    run_git(&repo_dir, &["branch", "Task/demo-1"]);
    run_git(
        &repo_dir,
        &[
            "symbolic-ref",
            "refs/heads/sym-branch",
            "refs/heads/Task/demo-1",
        ],
    );

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let expected_tip = reference_exact(&opened, "refs/heads/Task/demo-1")
        .unwrap()
        .id
        .expect("direct branch ref");

    // 1. Differently-cased loose ref must be rejected without creating worktree or admin dir.
    let wt_loose_case = tmp.path().join("wt-loose-case");
    let loose_case_err = add_attached_worktree(
        &opened,
        &env,
        "wt-loose-case",
        &wt_loose_case,
        "refs/heads/task/demo-1",
    )
    .unwrap_err();
    assert!(
        loose_case_err.contains("lookup worktree branch"),
        "expected branch lookup error for wrong-cased loose ref, got: {loose_case_err}"
    );
    let case_insensitive_fs =
        fs::symlink_metadata(opened.common_dir.join("refs/heads/task/demo-1")).is_ok();
    if case_insensitive_fs {
        assert!(
            loose_case_err.contains("casing mismatch"),
            "expected explicit casing mismatch on case-insensitive FS, got: {loose_case_err}"
        );
    }
    assert!(
        !wt_loose_case.exists() && !opened.common_dir.join("worktrees/wt-loose-case").exists(),
        "wrong-cased loose ref refusal must not create worktree or admin dir"
    );

    // 2. Symbolic branch ref must be rejected without creating worktree or admin dir.
    let wt_sym = tmp.path().join("wt-sym");
    let sym_err = add_attached_worktree(&opened, &env, "wt-sym", &wt_sym, "refs/heads/sym-branch")
        .unwrap_err();
    assert!(
        sym_err.contains("worktree branch must not be symbolic"),
        "expected symbolic branch refusal, got: {sym_err}"
    );
    assert!(
        !wt_sym.exists() && !opened.common_dir.join("worktrees/wt-sym").exists(),
        "symbolic branch refusal must not create worktree or admin dir"
    );

    // 3. Differently-cased packed ref must also be rejected without creating worktree or admin dir.
    run_git(&repo_dir, &["pack-refs", "--all"]);
    assert!(
        !opened.common_dir.join("refs/heads/Task/demo-1").exists(),
        "expected Task/demo-1 to be packed"
    );
    let opened_packed = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let wt_packed_case = tmp.path().join("wt-packed-case");
    let packed_case_err = add_attached_worktree(
        &opened_packed,
        &env,
        "wt-packed-case",
        &wt_packed_case,
        "refs/heads/task/demo-1",
    )
    .unwrap_err();
    assert!(
        packed_case_err.contains("lookup worktree branch"),
        "expected branch lookup error for wrong-cased packed ref, got: {packed_case_err}"
    );
    assert!(
        !wt_packed_case.exists()
            && !opened_packed
                .common_dir
                .join("worktrees/wt-packed-case")
                .exists(),
        "wrong-cased packed ref refusal must not create worktree or admin dir"
    );

    // 4. Exact-cased ref still attaches cleanly.
    let wt_exact = tmp.path().join("wt-exact");
    add_attached_worktree(
        &opened_packed,
        &env,
        "wt-exact",
        &wt_exact,
        "refs/heads/Task/demo-1",
    )
    .unwrap();
    let opened_wt = open_fail_closed(&wt_exact, &env, &OpenHooks::default()).unwrap();
    let wt_head = read_head(&opened_wt).unwrap();
    assert_eq!(wt_head.branch.as_deref(), Some("refs/heads/Task/demo-1"));
    assert_eq!(wt_head.id, Some(expected_tip));
}

#[test]
fn prospective_worktree_checkouts_apply_effective_attributes_file_and_isolate_caller_config() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    run_git(&repo_dir, &["config", "core.autocrlf", "false"]);
    let tip = commit_files(
        &repo_dir,
        &[(
            "file.txt", "hello
",
        )],
        "base",
    );

    for branch in [
        "topic/clean",
        "topic/filter",
        "topic/encoding",
        "topic/utf16",
    ] {
        run_git(&repo_dir, &["branch", branch, &tip.to_string()]);
    }

    let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();

    // Configure caller worktree-private `config.worktree` and caller-branch
    // `[includeIf "onbranch:main"]` with hostile `core.attributesFile` rules
    // (external smudge filter + unknown working-tree-encoding) plus a local
    // external filter definition. Neither caller rule may leak into prospective
    // detached or attached worktree preflights or materializations!
    run_git(&repo_dir, &["config", "extensions.worktreeConfig", "true"]);
    run_git(
        &repo_dir,
        &["config", "filter.callerext.smudge", "must-not-run"],
    );
    let caller_attrs = common_dir.join("caller-attrs");
    fs::write(
        &caller_attrs,
        "*.txt filter=callerext working-tree-encoding=UNKNOWN-CALLER-ENC\n",
    )
    .unwrap();
    run_git(
        &repo_dir,
        &[
            "config",
            "--worktree",
            "core.attributesFile",
            caller_attrs.to_str().unwrap(),
        ],
    );
    let main_attrs = common_dir.join("main-attrs");
    fs::write(
        &main_attrs,
        "*.txt filter=callerext working-tree-encoding=UNKNOWN-MAIN-ENC\n",
    )
    .unwrap();
    fs::write(
        common_dir.join("main-policy"),
        format!("[core]\n\tattributesFile = {}\n", main_attrs.display()),
    )
    .unwrap();
    run_git(
        &repo_dir,
        &["config", "includeIf.onbranch:main.path", "main-policy"],
    );

    // Configure target `[includeIf "gitdir:..."]` and `[includeIf "onbranch:..."]`
    // `core.attributesFile` rules for external filters, unknown encoding, and valid UTF-16.
    let filter_attrs = common_dir.join("target-filter-attrs");
    fs::write(&filter_attrs, "*.txt filter=targetext\n").unwrap();
    fs::write(
        common_dir.join("target-filter-policy"),
        format!(
            "[core]\n\tattributesFile = {}\n[filter \"targetext\"]\n\tsmudge = must-not-run\n",
            filter_attrs.display()
        ),
    )
    .unwrap();

    let bad_enc_attrs = common_dir.join("target-bad-enc-attrs");
    fs::write(
        &bad_enc_attrs,
        "*.txt working-tree-encoding=NOT-A-CHARSET\n",
    )
    .unwrap();
    fs::write(
        common_dir.join("target-bad-enc-policy"),
        format!("[core]\n\tattributesFile = {}\n", bad_enc_attrs.display()),
    )
    .unwrap();

    let utf16_attrs = common_dir.join("target-utf16-attrs");
    fs::write(&utf16_attrs, "*.txt working-tree-encoding=UTF-16LE-BOM\n").unwrap();
    fs::write(
        common_dir.join("target-utf16-policy"),
        format!("[core]\n\tattributesFile = {}\n", utf16_attrs.display()),
    )
    .unwrap();

    for (wt_name, policy) in [
        ("det-filter", "target-filter-policy"),
        ("det-enc", "target-bad-enc-policy"),
        ("det-utf16", "target-utf16-policy"),
        ("att-gd-filter", "target-filter-policy"),
        ("att-gd-enc", "target-bad-enc-policy"),
    ] {
        let key = format!(
            "includeIf.gitdir:{}.path",
            common_dir.join("worktrees").join(wt_name).display()
        );
        run_git(&repo_dir, &["config", &key, policy]);
    }
    run_git(
        &repo_dir,
        &[
            "config",
            "includeIf.onbranch:topic/filter.path",
            "target-filter-policy",
        ],
    );
    run_git(
        &repo_dir,
        &[
            "config",
            "includeIf.onbranch:topic/encoding.path",
            "target-bad-enc-policy",
        ],
    );
    run_git(
        &repo_dir,
        &[
            "config",
            "includeIf.onbranch:topic/utf16.path",
            "target-utf16-policy",
        ],
    );

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let committer = ActorSignature {
        name: "Actor".into(),
        email: "actor@example.invalid".into(),
        unix_seconds: 1_700_000_000,
        offset_minutes: 0,
    };

    // 1. Detached worktree (config_override = None): isolated from caller
    //    config.worktree and onbranch:main core.attributesFile.
    let det_clean = tmp.path().join("det-clean");
    add_detached_worktree_with_committer(
        &opened,
        &env,
        "det-clean",
        &det_clean,
        tip,
        &committer,
        None,
    )
    .unwrap();
    assert_eq!(fs::read(det_clean.join("file.txt")).unwrap(), b"hello\n");

    // 2. Detached worktree: honors target includeIf.gitdir core.attributesFile
    //    for external smudge filter refusal (before prepare_parent or disk writes).
    let mut prepared = false;
    let det_filter = tmp.path().join("det-filter");
    let mut prep_filter = || -> Result<(), String> {
        prepared = true;
        Ok(())
    };
    let err = add_detached_worktree_with_committer(
        &opened,
        &env,
        "det-filter",
        &det_filter,
        tip,
        &committer,
        Some(&mut prep_filter),
    )
    .unwrap_err();
    assert!(
        err.contains("external filter"),
        "expected external filter refusal for detached gitdir attributesFile, got: {err}"
    );
    assert!(!prepared, "prepare_parent must not run on filter refusal");
    assert!(!det_filter.exists() && !common_dir.join("worktrees/det-filter").exists());

    // 3. Detached worktree: honors target includeIf.gitdir core.attributesFile
    //    for unknown working-tree-encoding refusal.
    let det_enc = tmp.path().join("det-enc");
    let err = add_detached_worktree_with_committer(
        &opened, &env, "det-enc", &det_enc, tip, &committer, None,
    )
    .unwrap_err();
    assert!(
        err.contains("encoding"),
        "expected encoding refusal for detached gitdir attributesFile, got: {err}"
    );
    assert!(!det_enc.exists() && !common_dir.join("worktrees/det-enc").exists());

    // 4. Detached worktree: honors target includeIf.gitdir core.attributesFile
    //    during materialization as well (UTF-16LE-BOM).
    let det_utf16 = tmp.path().join("det-utf16");
    add_detached_worktree_with_committer(
        &opened,
        &env,
        "det-utf16",
        &det_utf16,
        tip,
        &committer,
        None,
    )
    .unwrap();
    let det_utf16_bytes = fs::read(det_utf16.join("file.txt")).unwrap();
    assert!(
        det_utf16_bytes.starts_with(&[0xff, 0xfe]),
        "expected UTF-16LE BOM from target gitdir attributesFile, got: {det_utf16_bytes:?}"
    );

    // 5. Attached worktree: isolated from caller config.worktree and onbranch:main
    //    core.attributesFile.
    let att_clean = tmp.path().join("att-clean");
    add_attached_worktree(
        &opened,
        &env,
        "att-clean",
        &att_clean,
        "refs/heads/topic/clean",
    )
    .unwrap();
    assert_eq!(fs::read(att_clean.join("file.txt")).unwrap(), b"hello\n");

    // 6. Attached worktree: honors target includeIf.onbranch core.attributesFile
    //    for external filter and unknown working-tree-encoding refusals.
    let att_br_filter = tmp.path().join("att-br-filter");
    let err = add_attached_worktree(
        &opened,
        &env,
        "att-br-filter",
        &att_br_filter,
        "refs/heads/topic/filter",
    )
    .unwrap_err();
    assert!(
        err.contains("external filter"),
        "expected external filter refusal for attached onbranch attributesFile, got: {err}"
    );
    assert!(!att_br_filter.exists() && !common_dir.join("worktrees/att-br-filter").exists());

    let att_br_enc = tmp.path().join("att-br-enc");
    let err = add_attached_worktree(
        &opened,
        &env,
        "att-br-enc",
        &att_br_enc,
        "refs/heads/topic/encoding",
    )
    .unwrap_err();
    assert!(
        err.contains("encoding"),
        "expected encoding refusal for attached onbranch attributesFile, got: {err}"
    );
    assert!(!att_br_enc.exists() && !common_dir.join("worktrees/att-br-enc").exists());

    // 7. Attached worktree: honors target includeIf.gitdir core.attributesFile
    //    for external filter and unknown working-tree-encoding refusals.
    let att_gd_filter = tmp.path().join("att-gd-filter");
    let err = add_attached_worktree(
        &opened,
        &env,
        "att-gd-filter",
        &att_gd_filter,
        "refs/heads/topic/clean",
    )
    .unwrap_err();
    assert!(
        err.contains("external filter"),
        "expected external filter refusal for attached gitdir attributesFile, got: {err}"
    );
    assert!(!att_gd_filter.exists() && !common_dir.join("worktrees/att-gd-filter").exists());

    let att_gd_enc = tmp.path().join("att-gd-enc");
    let err = add_attached_worktree(
        &opened,
        &env,
        "att-gd-enc",
        &att_gd_enc,
        "refs/heads/topic/clean",
    )
    .unwrap_err();
    assert!(
        err.contains("encoding"),
        "expected encoding refusal for attached gitdir attributesFile, got: {err}"
    );
    assert!(!att_gd_enc.exists() && !common_dir.join("worktrees/att-gd-enc").exists());

    // 8. Attached worktree: honors target includeIf.onbranch core.attributesFile
    //    during materialization (UTF-16LE-BOM).
    let att_utf16 = tmp.path().join("att-utf16");
    add_attached_worktree(
        &opened,
        &env,
        "att-utf16",
        &att_utf16,
        "refs/heads/topic/utf16",
    )
    .unwrap();
    let att_utf16_bytes = fs::read(att_utf16.join("file.txt")).unwrap();
    assert!(
        att_utf16_bytes.starts_with(&[0xff, 0xfe]),
        "expected UTF-16LE BOM from target onbranch attributesFile, got: {att_utf16_bytes:?}"
    );
}

#[test]
fn worktree_checkout_consumes_preflighted_info_attributes_across_prepare_parent_swap() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let env = clean_env_minimal();

    // Root `.gitattributes` sets LF, while `<commondir>/info/attributes` overrides to CRLF.
    commit_files(
        &repo_dir,
        &[
            (".gitattributes", "*.txt text eol=lf\n"),
            ("a.txt", "line1\nline2\n"),
        ],
        "seed repo",
    );
    let head =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    let info_attributes = info_dir.join("attributes");
    fs::write(&info_attributes, "*.txt text eol=crlf\n").unwrap();

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let committer = ActorSignature {
        name: "Tester".into(),
        email: "tester@example.invalid".into(),
        unix_seconds: 1_700_000_000,
        offset_minutes: 0,
    };

    // Between preflight and materialization, swap `<commondir>/info` to a symlink
    // pointing at a directory containing a FIFO `attributes`. Materialization must
    // consume the preflighted bytes without touching the swapped path.
    let trap_info = tmp.path().join("trap-info");
    fs::create_dir(&trap_info).unwrap();
    make_fifo(&trap_info.join("attributes"));

    let dest = tmp.path().join("wt-frozen-info");
    let info_dir_hook = info_dir.clone();
    let trap_info_hook = trap_info.clone();
    let mut prep = move || -> Result<(), String> {
        fs::remove_dir_all(&info_dir_hook).map_err(|e| e.to_string())?;
        symlink(&trap_info_hook, &info_dir_hook).map_err(|e| e.to_string())?;
        Ok(())
    };

    add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-frozen-info",
        &dest,
        head,
        &committer,
        Some(&mut prep),
    )
    .expect("worktree checkout must consume preflighted info/attributes without rereading disk");

    assert_eq!(
        fs::read(dest.join("a.txt")).unwrap(),
        b"line1\r\nline2\r\n",
        "info/attributes (eol=crlf) must override root .gitattributes (eol=lf)"
    );

    // Restoring info/attributes with an external smudge filter must fail closed
    // before creating the destination checkout.
    fs::remove_file(&info_dir).unwrap();
    fs::create_dir_all(&info_dir).unwrap();
    fs::write(info_dir.join("attributes"), "*.txt filter=ext\n").unwrap();
    let mut cfg = fs::read_to_string(repo_dir.join(".git/config")).unwrap();
    cfg.push_str("\n[filter \"ext\"]\n\tsmudge = cat\n");
    fs::write(repo_dir.join(".git/config"), cfg).unwrap();

    let opened_ext = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let blocked_dest = tmp.path().join("wt-ext-filter");
    let err = add_detached_worktree_with_committer(
        &opened_ext,
        &env,
        "wt-ext-filter",
        &blocked_dest,
        head,
        &committer,
        None,
    )
    .unwrap_err();
    assert!(
        err.contains("external filter") && err.contains("ext"),
        "expected external smudge filter refusal from info/attributes, got: {err}"
    );
    assert!(!blocked_dest.exists());
}

#[test]
fn worktree_checkout_honors_info_attributes_over_conflicting_nested_gitattributes() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let env = clean_env_minimal();

    commit_files(
        &repo_dir,
        &[
            ("sub/.gitattributes", "*.txt text eol=lf\n"),
            ("sub/a.txt", "line1\nline2\n"),
        ],
        "seed nested gitattributes",
    );
    let head =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    let info_attributes = info_dir.join("attributes");
    fs::write(&info_attributes, "sub/*.txt text eol=crlf\n").unwrap();

    let check_attr = run_git(&repo_dir, &["check-attr", "text", "eol", "--", "sub/a.txt"]);
    assert!(
        check_attr.contains("text: set") && check_attr.contains("eol: crlf"),
        "expected git check-attr to give info/attributes precedence over sub/.gitattributes: {check_attr}"
    );

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    let committer = ActorSignature {
        name: "Tester".into(),
        email: "tester@example.invalid".into(),
        unix_seconds: 1_700_000_000,
        offset_minutes: 0,
    };
    let info_attributes_hook = info_attributes.clone();
    let mut prep = move || -> Result<(), String> {
        fs::remove_file(&info_attributes_hook).map_err(|e| e.to_string())?;
        make_fifo(&info_attributes_hook);
        Ok(())
    };
    let dest = tmp.path().join("wt-nested-info");
    add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-nested-info",
        &dest,
        head,
        &committer,
        Some(&mut prep),
    )
    .expect("worktree checkout must honor preflighted info/attributes over nested rule");

    assert_eq!(
        fs::read(dest.join("sub/a.txt")).unwrap(),
        b"line1\r\nline2\r\n",
        "info/attributes (eol=crlf) must override nested sub/.gitattributes (eol=lf)"
    );
}
