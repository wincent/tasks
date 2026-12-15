use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::fixtures::{
    ChildGuard, CliOpts, PtyRunConfig, TriggerWriter, apply_cleanup, build_criss_cross_history,
    clean_env, init_tasks_repo_with, invoke_cli, invoke_cli_with, run_git, run_tasks_stdout_pty,
    tasks_cmd, test_sig_env, wait_until,
};

use gix::objs::tree::EntryKind;
use tasks::cli::workflow::{
    TaskSessionRecord, checkout_use_lock_path, run_cleanup, task_lock_path, write_task_session,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::reference_exact;
use tasks::state::{StateLock, probe_lock_held, repo_state_dir};
use tasks::store::{TaskStore, metadata_lock_path};
use tasks::terminal::Presentation;
use tempfile::TempDir;

fn branch_exists(repo_dir: &Path, home: &Path, full_ref: &str) -> bool {
    let env = clean_env(home);
    let opened = open_fail_closed(repo_dir, &env, &OpenHooks::default()).unwrap();
    reference_exact(&opened, full_ref).is_ok()
}

#[test]
fn cleanup_branch_reservations_primary_rebase_bisect_and_invalid_worktree() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "RES", Some("main"), true);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    // 1. Primary checkout checked out to `task/res-1` reserves the branch in both preview and --apply.
    run_git(&repo_dir, &["checkout", "-b", "task/res-1", "main"]);
    let (code, prev, _) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(code, 0);
    assert!(
        prev.contains(&format!(
            "Keep branch task/res-1: still checked out at {}\n",
            repo_dir.display()
        )),
        "expected primary checkout reservation in preview, got:\n{prev}"
    );
    let (code, apply, _) = invoke_cli(&repo_dir, &home, &["cleanup", "1", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply, prev);
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/res-1"));
    run_git(&repo_dir, &["checkout", "main"]);

    // 2. Active rebase (`rebase-merge` head-name + update-refs, and `rebase-apply` head-name)
    //    and active bisect (`BISECT_START` short name + full ref) reserve branches even when detached.
    for n in 2..=6 {
        run_git(&repo_dir, &["branch", &format!("task/res-{n}"), "main"]);
    }
    let wt_rebase_merge = wt_base.join("wt-rebase-merge");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "--detach",
            wt_rebase_merge.to_str().unwrap(),
            "main",
        ],
    );
    let rm_gitdir = repo_dir.join(".git/worktrees/wt-rebase-merge");
    fs::create_dir_all(rm_gitdir.join("rebase-merge")).unwrap();
    fs::write(
        rm_gitdir.join("rebase-merge/head-name"),
        "refs/heads/task/res-2\n",
    )
    .unwrap();
    let main_oid = run_git(&repo_dir, &["rev-parse", "main"])
        .trim()
        .to_string();
    fs::write(
        rm_gitdir.join("rebase-merge/update-refs"),
        format!("refs/heads/task/res-3\n{main_oid}\n{main_oid}\n"),
    )
    .unwrap();

    let wt_rebase_apply = wt_base.join("wt-rebase-apply");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "--detach",
            wt_rebase_apply.to_str().unwrap(),
            "main",
        ],
    );
    let ra_gitdir = repo_dir.join(".git/worktrees/wt-rebase-apply");
    fs::create_dir_all(ra_gitdir.join("rebase-apply")).unwrap();
    fs::write(
        ra_gitdir.join("rebase-apply/head-name"),
        "refs/heads/task/res-4\n",
    )
    .unwrap();

    let wt_bisect_short = wt_base.join("wt-bisect-short");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "--detach",
            wt_bisect_short.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(
        repo_dir.join(".git/worktrees/wt-bisect-short/BISECT_START"),
        "task/res-5\n",
    )
    .unwrap();

    let wt_bisect_full = wt_base.join("wt-bisect-full");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "--detach",
            wt_bisect_full.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(
        repo_dir.join(".git/worktrees/wt-bisect-full/BISECT_START"),
        "refs/heads/task/res-6\n",
    )
    .unwrap();

    let (code, prev, _) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0);
    for want in [
        "Would remove branch task/res-1\n",
        &format!(
            "Keep branch task/res-2: rebase at {} still uses the branch\n",
            wt_rebase_merge.display()
        ),
        "Keep branch task/res-3: rebase at .git/worktrees/wt-rebase-merge/rebase-merge will update the branch\n",
        &format!(
            "Keep branch task/res-4: rebase at {} still uses the branch\n",
            wt_rebase_apply.display()
        ),
        &format!(
            "Keep branch task/res-5: bisect at {} still uses the branch\n",
            wt_bisect_short.display()
        ),
        &format!(
            "Keep branch task/res-6: bisect at {} still uses the branch\n",
            wt_bisect_full.display()
        ),
    ] {
        assert!(prev.contains(want), "missing {want:?} in preview:\n{prev}");
    }

    let (code, apply, _) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply, prev.replace("Would remove ", "Removed "));
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/res-1"));
    for n in 2..=6 {
        assert!(
            branch_exists(&repo_dir, &home, &format!("refs/heads/task/res-{n}")),
            "reserved branch task/res-{n} was deleted!"
        );
    }

    // 3. Invalid worktree keeps all branches with `cannot check branch use in invalid worktree ...; inspect \`git worktree list\``.
    run_git(&repo_dir, &["branch", "task/res-7", "main"]);
    let wt_broken = wt_base.join("wt-broken");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "--detach",
            wt_broken.to_str().unwrap(),
            "main",
        ],
    );
    fs::remove_dir_all(&wt_broken).unwrap();

    let want_invalid = format!(
        "Keep branch task/res-7: cannot check branch use in invalid worktree {}; inspect `git worktree list`\n",
        wt_broken.display()
    );
    let (code, prev, _) = invoke_cli(&repo_dir, &home, &["cleanup", "7"]);
    assert_eq!(code, 0);
    assert!(
        prev.contains(&want_invalid),
        "expected invalid worktree reason in preview, got:\n{prev}"
    );
    let (code, apply, _) = invoke_cli(&repo_dir, &home, &["cleanup", "7", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply, prev);
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/res-7"));
}

#[test]
fn cleanup_refuses_submodule_nested_git_and_nested_worktree_in_preview_and_apply() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "SUB", Some("main"), true);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    // Create a commit containing a gitlink (`Mode::COMMIT`) and merge it into main so
    // `task/sub-1` is integrated into `main` while its checkout contains a submodule.
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let (base_commit_id, base_tree) = {
        let base_commit = opened.repo.head_commit().unwrap();
        (base_commit.id, base_commit.tree_id().unwrap().detach())
    };
    let fake_submod_oid =
        gix::ObjectId::from_hex(b"2222222222222222222222222222222222222222").unwrap();
    let mut editor = opened.repo.edit_tree(base_tree).unwrap();
    editor
        .upsert("vendor/sub", EntryKind::Commit, fake_submod_oid)
        .unwrap();
    let sub_tree = editor.write().unwrap().detach();
    let sub_commit = opened
        .repo
        .write_object(gix::objs::Commit {
            tree: sub_tree,
            parents: vec![base_commit_id].into(),
            author: gix::actor::Signature {
                name: "Test User".into(),
                email: "test@example.invalid".into(),
                time: gix::date::Time::new(1_700_000_100, 0),
            },
            committer: gix::actor::Signature {
                name: "Test User".into(),
                email: "test@example.invalid".into(),
                time: gix::date::Time::new(1_700_000_100, 0),
            },
            encoding: None,
            message: "add gitlink\n".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();
    drop(opened);

    run_git(
        &repo_dir,
        &["branch", "task/sub-1", &sub_commit.to_string()],
    );
    // Use a separate topic `with-sub` at `sub_commit` so main itself stays clean for tasks 2 and 3.
    run_git(&repo_dir, &["branch", "with-sub", &sub_commit.to_string()]);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Submodule task",
            "--topic",
            "with-sub",
            "--body",
            "Has gitlink",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let wt1 = wt_base.join("wt-sub-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt1.to_str().unwrap(), "task/sub-1"],
    );

    // Task 2: nested `.git` repository inside an ignored directory so `status` is clean.
    run_git(&repo_dir, &["branch", "task/sub-2", "main"]);
    let wt2 = wt_base.join("wt-sub-2");
    run_git(
        &repo_dir,
        &["worktree", "add", wt2.to_str().unwrap(), "task/sub-2"],
    );
    fs::write(
        repo_dir.join(".git/info/exclude"),
        "nested-repo/\nnested-wt/\n",
    )
    .unwrap();
    let nested_repo = wt2.join("nested-repo");
    fs::create_dir(&nested_repo).unwrap();
    run_git(&nested_repo, &["init", "-b", "main"]);

    // Task 3: nested registered worktree inside an ignored directory.
    run_git(&repo_dir, &["branch", "task/sub-3", "main"]);
    let wt3 = wt_base.join("wt-sub-3");
    run_git(
        &repo_dir,
        &["worktree", "add", wt3.to_str().unwrap(), "task/sub-3"],
    );
    let nested_wt = wt3.join("nested-wt");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "--detach",
            nested_wt.to_str().unwrap(),
            "main",
        ],
    );

    let (code, prev, prev_err) = invoke_cli_with(
        &repo_dir,
        &["cleanup"],
        CliOpts {
            stderr_is_tty: true,
            stderr_columns: 100,
            terminal_status_env: Some("off"),
            ..CliOpts::piped(&home)
        },
    );
    assert_eq!(code, 0);
    // 0 removals -> TTY hint must be suppressed!
    assert!(
        prev_err.is_empty(),
        "expected suppressed TTY hint when 0 items would be removed, got: {prev_err:?}"
    );
    for want in [
        format!("Keep {}: checkout contains a submodule\n", wt1.display()),
        format!(
            "Keep {}: nested Git repository at {}\n",
            wt2.display(),
            nested_repo.display()
        ),
        format!(
            "Keep {}: checkout contains another registered worktree\n",
            wt3.display()
        ),
        format!(
            "Keep branch task/sub-1: still checked out at {}\n",
            wt1.display()
        ),
        format!(
            "Keep branch task/sub-2: still checked out at {}\n",
            wt2.display()
        ),
        format!(
            "Keep branch task/sub-3: still checked out at {}\n",
            wt3.display()
        ),
    ] {
        assert!(prev.contains(&want), "missing {want:?} in preview:\n{prev}");
    }

    let (code, apply, _) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply, prev);
    assert!(wt1.exists() && wt2.exists() && wt3.exists());
    for n in 1..=3 {
        assert!(branch_exists(
            &repo_dir,
            &home,
            &format!("refs/heads/task/sub-{n}")
        ));
    }
}

#[test]
fn cleanup_protected_topics_case_insensitive_uncommitted_and_invalid_bucket() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "TOP", Some("main"), true);
    let tasks_wt = repo_dir.join("tasks");

    // 1. Committed mixed-case colliding topics: must normalize case-insensitively and
    //    deterministically cite the lexicographically smallest task ID (TOP-1 over TOP-2).
    run_git(&repo_dir, &["branch", "task/top-10", "main"]);
    fs::write(
        tasks_wt.join("TOP-1 First.md"),
        "# TOP-1: First\n\nStatus: open\nTopic: task/TOP-10\n\n## Description\n\nFirst.\n",
    )
    .unwrap();
    fs::write(
        tasks_wt.join("TOP-2 Second.md"),
        "# TOP-2: Second\n\nStatus: open\nTopic: TASK/Top-10\n\n## Description\n\nSecond.\n",
    )
    .unwrap();
    run_git(&tasks_wt, &["add", "TOP-1 First.md", "TOP-2 Second.md"]);
    run_git(&tasks_wt, &["commit", "-m", "record mixed-case topics"]);

    // 2. Uncommitted working-tree topics (both root untracked and archive untracked)
    //    must ALSO protect their target branches in both preview and --apply!
    run_git(&repo_dir, &["branch", "task/top-11", "main"]);
    run_git(&repo_dir, &["branch", "task/top-12", "main"]);
    fs::write(
        tasks_wt.join("TOP-3 Uncommitted root.md"),
        "# TOP-3: Uncommitted root\n\nStatus: open\nTopic: TASK/top-11\n\n## Description\n\nRoot.\n",
    )
    .unwrap();
    fs::create_dir_all(tasks_wt.join("archive/0")).unwrap();
    fs::write(
        tasks_wt.join("archive/0/TOP-4 Uncommitted archive.md"),
        "# TOP-4: Uncommitted archive\n\nStatus: done\nTopic: task/TOP-12\n\n## Description\n\nArchived.\n",
    )
    .unwrap();

    // 3. Local deletion/edit of TOP-1 & TOP-2 must NOT hide their committed Topic:!
    fs::remove_file(tasks_wt.join("TOP-1 First.md")).unwrap();
    fs::write(
        tasks_wt.join("TOP-2 Second.md"),
        "# TOP-2: Second\n\nStatus: open\n\n## Description\n\nRemoved topic locally.\n",
    )
    .unwrap();

    let (code, prev, _) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0);
    for want in [
        "Keep branch task/top-10: branch is the recorded destination for TOP-1; retarget that task first\n",
        "Keep branch task/top-11: branch is the recorded destination for TOP-3; retarget that task first\n",
        "Keep branch task/top-12: branch is the recorded destination for TOP-4; retarget that task first\n",
    ] {
        assert!(prev.contains(want), "missing {want:?} in preview:\n{prev}");
    }
    let (code, apply, _) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply, prev);
    for n in [10, 11, 12] {
        assert!(branch_exists(
            &repo_dir,
            &home,
            &format!("refs/heads/task/top-{n}")
        ));
    }

    // 4. Invalid archive bucket directory committed on `refs/heads/tasks` must fail closed
    //    with `cannot verify task destinations: ...` and keep all branches!
    run_git(
        &tasks_wt,
        &["checkout", "--", "TOP-1 First.md", "TOP-2 Second.md"],
    );
    fs::remove_file(tasks_wt.join("TOP-3 Uncommitted root.md")).unwrap();
    fs::remove_file(tasks_wt.join("archive/0/TOP-4 Uncommitted archive.md")).unwrap();
    fs::create_dir_all(tasks_wt.join("archive/bogus")).unwrap();
    fs::write(tasks_wt.join("archive/bogus/placeholder.txt"), "bad\n").unwrap();
    run_git(&tasks_wt, &["add", "archive/bogus/placeholder.txt"]);
    run_git(&tasks_wt, &["commit", "-m", "add invalid archive bucket"]);

    run_git(&repo_dir, &["branch", "task/top-20", "main"]);
    let (code, prev, _) = invoke_cli(&repo_dir, &home, &["cleanup", "20"]);
    assert_eq!(code, 0);
    assert!(
        prev.contains("Keep branch task/top-20: cannot verify task destinations:")
            && prev.contains("expected an archive bucket directory"),
        "expected fail-closed invalid archive bucket reason, got:\n{prev}"
    );
    let (code, apply, _) = invoke_cli(&repo_dir, &home, &["cleanup", "20", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply, prev);
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/top-20"));
}

#[test]
fn cleanup_protects_legacy_prefix_topics_committed_and_uncommitted() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "NEW", Some("main"), true);
    let tasks_wt = repo_dir.join("tasks");

    // Create candidate task branches under the current prefix (`NEW`) that are still
    // referenced as `Topic:` destinations by legacy-prefix (`OLD`) tickets:
    // - committed active legacy-prefix ticket (`OLD-1`)
    // - committed archived legacy-prefix ticket (`archive/0/OLD-2`)
    // - uncommitted working-tree legacy-prefix ticket (`OLD-3`)
    run_git(&repo_dir, &["branch", "task/new-10", "main"]);
    run_git(&repo_dir, &["branch", "task/new-11", "main"]);
    run_git(&repo_dir, &["branch", "task/new-12", "main"]);
    fs::create_dir_all(tasks_wt.join("archive/0")).unwrap();
    fs::write(
        tasks_wt.join("OLD-1 Legacy active.md"),
        "# OLD-1: Legacy active\n\nStatus: open\nTopic: task/new-10\n\n## Description\n\nLegacy.\n",
    )
    .unwrap();
    fs::write(
        tasks_wt.join("archive/0/OLD-2 Legacy archived.md"),
        "# OLD-2: Legacy archived\n\nStatus: done\nTopic: task/new-11\n\n## Description\n\nArchived legacy.\n",
    )
    .unwrap();
    run_git(
        &tasks_wt,
        &[
            "add",
            "OLD-1 Legacy active.md",
            "archive/0/OLD-2 Legacy archived.md",
        ],
    );
    run_git(&tasks_wt, &["commit", "-m", "record legacy prefix topics"]);

    // Uncommitted working-tree legacy-prefix ticket.
    fs::write(
        tasks_wt.join("OLD-3 Legacy working.md"),
        "# OLD-3: Legacy working\n\nStatus: open\nTopic: task/new-12\n\n## Description\n\nWorking legacy.\n",
    )
    .unwrap();

    // Preview must keep all three branches and cite their legacy-prefix task IDs.
    let (code, prev, err) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0, "cleanup preview failed: {err}");
    for want in [
        "Keep branch task/new-10: branch is the recorded destination for OLD-1; retarget that task first\n",
        "Keep branch task/new-11: branch is the recorded destination for OLD-2; retarget that task first\n",
        "Keep branch task/new-12: branch is the recorded destination for OLD-3; retarget that task first\n",
    ] {
        assert!(prev.contains(want), "missing {want:?} in preview:\n{prev}");
    }

    // `--apply` must keep all three branches intact.
    let (code, apply, err) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "cleanup --apply failed: {err}");
    assert_eq!(apply, prev);
    for n in [10, 11, 12] {
        assert!(
            branch_exists(&repo_dir, &home, &format!("refs/heads/task/new-{n}")),
            "legacy-prefix Topic: must protect task/new-{n} from cleanup --apply"
        );
    }
}

#[test]
fn cleanup_destination_selection_malformed_dirty_and_detached_tasks_worktree() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "DST", Some("main"), true);
    let tasks_wt = repo_dir.join("tasks");

    // 1. Task 1: malformed ticket with conflict markers -> MUST NOT fall back to main!
    run_git(&repo_dir, &["branch", "task/dst-1", "main"]);
    fs::write(
        tasks_wt.join("DST-1 Conflicted.md"),
        "# DST-1: Conflicted\n\n<<<<<<< HEAD\nTopic: feature\n=======\nTopic: other\n>>>>>>> branch\n",
    )
    .unwrap();
    run_git(&tasks_wt, &["add", "DST-1 Conflicted.md"]);
    run_git(&tasks_wt, &["commit", "-m", "commit conflicted ticket"]);

    // 2. Task 2: invalid UTF-8 ticket -> MUST NOT fall back to main!
    run_git(&repo_dir, &["branch", "task/dst-2", "main"]);
    fs::write(tasks_wt.join("DST-2 BadUtf8.md"), b"\xff\xfeTopic: x\n").unwrap();
    run_git(&tasks_wt, &["add", "DST-2 BadUtf8.md"]);
    run_git(&tasks_wt, &["commit", "-m", "commit invalid utf8 ticket"]);

    // 3. Task 3: valid committed ticket with uncommitted manual edit in `tasks/` -> kept!
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Dirty ticket", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");
    run_git(&repo_dir, &["branch", "task/dst-3", "main"]);
    fs::write(
        tasks_wt.join("DST-3 Dirty ticket.md"),
        "# DST-3: Dirty ticket\n\nStatus: open\nTopic: feature-dirty\n\n## Description\n\nEdited.\n",
    )
    .unwrap();

    // 4. Task 99: genuinely absent ticket (`TaskNotFound`) -> falls back to `main` and is eligible!
    run_git(&repo_dir, &["branch", "task/dst-99", "main"]);

    // Test preview + apply on tasks 1, 2, 3, and 99 (note: invalid UTF-8 in DST-2 is skipped
    // when checking DST-99 only after DST-2 is fixed, so test 1, 2, 3 first while DST-2 is bad,
    // then test 99 cleanly!).
    let (code, prev1, _) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(code, 0);
    assert!(
        prev1.contains("Keep branch task/dst-1: ") && prev1.contains("conflict"),
        "malformed conflicted ticket must not fall back to main, got:\n{prev1}"
    );
    let (code, prev2, _) = invoke_cli(&repo_dir, &home, &["cleanup", "2"]);
    assert_eq!(code, 0);
    assert!(
        prev2.contains("Keep branch task/dst-2: ") && prev2.contains("UTF-8"),
        "invalid UTF-8 ticket must not fall back to main, got:\n{prev2}"
    );
    let (code, prev3, _) = invoke_cli(&repo_dir, &home, &["cleanup", "3"]);
    assert_eq!(code, 0);
    assert!(
        prev3.contains("Keep branch task/dst-3: ") && prev3.contains("uncommitted changes"),
        "dirty ticket must be kept, got:\n{prev3}"
    );
    let (code, apply1, _) = invoke_cli(&repo_dir, &home, &["cleanup", "1", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply1, prev1);
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/dst-1"));
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/dst-2"));
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/dst-3"));

    // Clean up malformed tickets so committed_topics succeeds, then verify TaskNotFound (99) removes!
    run_git(
        &tasks_wt,
        &["rm", "-f", "DST-1 Conflicted.md", "DST-2 BadUtf8.md"],
    );
    run_git(&tasks_wt, &["commit", "-m", "remove malformed tickets"]);
    run_git(&tasks_wt, &["checkout", "--", "DST-3 Dirty ticket.md"]);

    let (code, prev99, _) = invoke_cli(&repo_dir, &home, &["cleanup", "99"]);
    assert_eq!(code, 0);
    assert_eq!(prev99, "Would remove branch task/dst-99\n");
    let (code, apply99, _) = invoke_cli(&repo_dir, &home, &["cleanup", "99", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply99, "Removed branch task/dst-99\n");
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/dst-99"));

    // 5. Detached `tasks/` worktree: cleanup must keep candidates and exit 0 (not abort)!
    run_git(&tasks_wt, &["checkout", "--detach", "HEAD"]);
    let (code, prev_det, _) = invoke_cli(&repo_dir, &home, &["cleanup", "3"]);
    assert_eq!(code, 0);
    assert!(
        prev_det.contains("Keep branch task/dst-3: ")
            && prev_det.contains("committed tasks branch"),
        "detached tasks worktree should emit Keep line, got:\n{prev_det}"
    );
    let (code, apply_det, _) = invoke_cli(&repo_dir, &home, &["cleanup", "3", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply_det, prev_det);
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/dst-3"));
}

#[test]
fn cleanup_merge_attrs_committed_uncommitted_shallow_and_per_branch_mergeoptions() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "MRG", Some("main"), true);

    // Create a squashed branch `task/mrg-1` whose file content is already on `main`
    // (NOT a literal ancestor of `main`, so cleanup must run 3-way merge simulation!).
    run_git(&repo_dir, &["checkout", "-b", "task/mrg-1", "main"]);
    fs::write(repo_dir.join("notes.txt"), "squashed content\n").unwrap();
    run_git(&repo_dir, &["add", "notes.txt"]);
    run_git(&repo_dir, &["commit", "-m", "task work"]);

    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(repo_dir.join("notes.txt"), "squashed content\n").unwrap();
    run_git(&repo_dir, &["add", "notes.txt"]);
    run_git(&repo_dir, &["commit", "-m", "squash task/mrg-1 into main"]);

    // Baseline: without `.gitattributes` or `mergeoptions`, `task/mrg-1` is eligible.
    let (code, prev, _) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(code, 0);
    assert_eq!(prev, "Would remove branch task/mrg-1\n");

    // 1. Uncommitted `*.txt merge=union` in checked-out destination (`main`) working tree MUST refuse!
    fs::write(repo_dir.join(".gitattributes"), "*.txt merge=union\n").unwrap();
    let (code, prev_uncommitted, _) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(code, 0);
    assert!(
        prev_uncommitted
            .contains("Keep branch task/mrg-1: unsupported cleanup merge attribute at 'notes.txt'"),
        "expected uncommitted .gitattributes merge=union refusal, got:\n{prev_uncommitted}"
    );
    let (code, apply_uncommitted, _) = invoke_cli(&repo_dir, &home, &["cleanup", "1", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply_uncommitted, prev_uncommitted);
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/mrg-1"));

    // 2. Committed `*.txt merge=union` on `main` MUST refuse even if working tree clears `.gitattributes`
    //    AND when `main` is unchecked out!
    run_git(&repo_dir, &["add", ".gitattributes"]);
    run_git(&repo_dir, &["commit", "-m", "commit union merge attr"]);
    fs::write(repo_dir.join(".gitattributes"), "").unwrap();
    let (code, prev_committed, _) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(code, 0);
    assert!(
        prev_committed
            .contains("Keep branch task/mrg-1: unsupported cleanup merge attribute at 'notes.txt'"),
        "expected committed .gitattributes merge=union refusal even when cleared in WT, got:\n{prev_committed}"
    );
    run_git(&repo_dir, &["checkout", "--", ".gitattributes"]);

    // Switch primary checkout away from `main` so `main` is unchecked out (`checked_out = false`):
    // committed `.gitattributes` on `main` STILL refuses!
    run_git(&repo_dir, &["checkout", "--detach", "HEAD"]);
    let (code, prev_unchecked, _) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(code, 0);
    assert!(
        prev_unchecked
            .contains("Keep branch task/mrg-1: unsupported cleanup merge attribute at 'notes.txt'"),
        "expected committed .gitattributes refusal when destination unchecked out, got:\n{prev_unchecked}"
    );
    run_git(&repo_dir, &["checkout", "main"]);
    run_git(&repo_dir, &["rm", "-f", ".gitattributes"]);
    run_git(&repo_dir, &["commit", "-m", "remove merge attr"]);

    // 3. Per-branch merge config error (`branch.main.mergeoptions`) keeps `task/mrg-1` without
    //    aborting cleanup of another eligible branch `task/mrg-2` (fast-forward ancestor of `other`).
    run_git(&repo_dir, &["branch", "other", "main"]);
    run_git(&repo_dir, &["branch", "task/mrg-2", "other"]);
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", "On main", "--body", "One"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "On other", "--topic", "other", "--body", "Two"],
    );
    assert_eq!(code, 0, "{err}");
    run_git(
        &repo_dir,
        &["config", "branch.main.mergeoptions", "--no-ff"],
    );

    let (code, prev_opts, _) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0);
    assert!(
        prev_opts.contains(
            "Keep branch task/mrg-1: unsupported cleanup merge policy: branch.main.mergeoptions\n"
        ),
        "expected per-item Keep for branch.main.mergeoptions, got:\n{prev_opts}"
    );
    assert!(
        prev_opts.contains("Would remove branch task/mrg-2\n"),
        "expected eligible task/mrg-2 to continue, got:\n{prev_opts}"
    );
    let (code, apply_opts, _) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply_opts, prev_opts.replace("Would remove ", "Removed "));
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/mrg-1"));
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/mrg-2"));

    // 4. Shallow clone reports `cannot simulate cleanup merge with shallow history` on missing
    //    merge-base / non-ancestor squash check (instead of returning `branch is not merged`).
    let shallow_tmp = TempDir::new().unwrap();
    let origin = shallow_tmp.path().join("origin");
    fs::create_dir(&origin).unwrap();
    run_git(&origin, &["init", "-b", "main"]);
    run_git(&origin, &["config", "user.name", "Test User"]);
    run_git(&origin, &["config", "user.email", "test@example.invalid"]);
    fs::write(origin.join("f.txt"), "v1\n").unwrap();
    run_git(&origin, &["add", "f.txt"]);
    run_git(&origin, &["commit", "-m", "c1"]);
    run_git(&origin, &["checkout", "-b", "task/shl-1", "main"]);
    fs::write(origin.join("f.txt"), "v2\n").unwrap();
    run_git(&origin, &["add", "f.txt"]);
    run_git(&origin, &["commit", "-m", "task"]);
    run_git(&origin, &["checkout", "main"]);
    fs::write(origin.join("f.txt"), "v2\n").unwrap();
    run_git(&origin, &["add", "f.txt"]);
    run_git(&origin, &["commit", "-m", "squash"]);

    let shallow = shallow_tmp.path().join("shallow");
    let origin_url = format!("file://{}", origin.display());
    run_git(
        shallow_tmp.path(),
        &[
            "clone",
            "--depth=1",
            "--no-single-branch",
            &origin_url,
            shallow.to_str().unwrap(),
        ],
    );
    run_git(&shallow, &["branch", "task/shl-1", "origin/task/shl-1"]);
    let shl_home = shallow_tmp.path().join("home");
    fs::create_dir(&shl_home).unwrap();
    let shl_env = clean_env(&shl_home);
    let shl_opened = open_fail_closed(&shallow, &shl_env, &OpenHooks::default()).unwrap();
    TaskStore::init(
        &shl_opened,
        &shl_env,
        "SHL",
        Some("main"),
        &test_sig_env(),
        false,
    )
    .unwrap();
    drop(shl_opened);

    let (code, prev_shl, _) = invoke_cli(&shallow, &shl_home, &["cleanup", "1"]);
    assert_eq!(code, 0);
    assert!(
        prev_shl
            .contains("Keep branch task/shl-1: cannot simulate cleanup merge with shallow history"),
        "expected shallow clone reason, got:\n{prev_shl}"
    );
    let (code, apply_shl, _) = invoke_cli(&shallow, &shl_home, &["cleanup", "1", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply_shl, prev_shl);
    assert!(branch_exists(&shallow, &shl_home, "refs/heads/task/shl-1"));
}

#[test]
fn cleanup_mixed_batch_ordering_locks_and_preview_matches_apply() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "MIX", Some("main"), true);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    // Create worktrees in deliberately unsorted order to verify Pass 1 sorting by cleaned path
    // and Pass 2 sorting by ref name, while mixing eligible and ineligible items:
    // - 1: clean eligible (`wt-z-ok`)
    // - 2: clean eligible (`wt-a-ok`)
    // - 3: dirty worktree (`wt-b-dirty`)
    // - 4: locked worktree (`wt-c-locked`)
    // - 5: mid-merge `MERGE_HEAD` (`wt-d-merge`)
    // - 6: `skip-worktree` index flag (`wt-e-skip`)
    // - 7: `assume-unchanged` index flag (`wt-f-assume`)
    // - 8: cwd-inside-worktree (`wt-g-cwd`) -> we run from inside `wt-g-cwd`!
    // - 9: busy task lock (`wt-h-tasklock`)
    // - 10: busy shared `checkout-use` lock (`wt-i-shlock`)
    let specs: &[(usize, &str)] = &[
        (1, "wt-z-ok"),
        (2, "wt-a-ok"),
        (3, "wt-b-dirty"),
        (4, "wt-c-locked"),
        (5, "wt-d-merge"),
        (6, "wt-e-skip"),
        (7, "wt-f-assume"),
        (8, "wt-g-cwd"),
        (9, "wt-h-tasklock"),
        (10, "wt-i-shlock"),
    ];
    let mut wts = Vec::new();
    for &(n, dir_name) in specs {
        let branch = format!("task/mix-{n}");
        run_git(&repo_dir, &["branch", &branch, "main"]);
        let wt_path = wt_base.join(dir_name);
        run_git(
            &repo_dir,
            &["worktree", "add", wt_path.to_str().unwrap(), &branch],
        );
        wts.push((n, wt_path));
    }

    // 3: dirty
    fs::write(wts[2].1.join("dirty.txt"), "uncommitted\n").unwrap();
    // 4: locked
    run_git(&repo_dir, &["worktree", "lock", wts[3].1.to_str().unwrap()]);
    // 5: MERGE_HEAD
    let main_oid = run_git(&repo_dir, &["rev-parse", "main"])
        .trim()
        .to_string();
    fs::write(
        repo_dir.join(".git/worktrees/wt-d-merge/MERGE_HEAD"),
        format!("{main_oid}\n"),
    )
    .unwrap();
    // 6: skip-worktree
    run_git(&wts[5].1, &["update-index", "--skip-worktree", "README.md"]);
    // 7: assume-unchanged
    run_git(
        &wts[6].1,
        &["update-index", "--assume-unchanged", "README.md"],
    );
    // 9: busy task lock
    let state_dir = repo_state_dir(&repo_dir.join(".git"));
    let _task_lock = StateLock::try_exclusive(&task_lock_path(&state_dir, "MIX", 9)).unwrap();
    // 10: busy shared checkout-use lock (as held by `tasks sh`)
    let _sh_lock = StateLock::try_shared(&checkout_use_lock_path(&state_dir, "MIX-10")).unwrap();

    // Run cleanup from inside `wt-g-cwd` (task 8)!
    let run_cwd = &wts[7].1;
    let (code, prev, prev_err) = invoke_cli_with(
        run_cwd,
        &["cleanup"],
        CliOpts {
            stderr_is_tty: true,
            stderr_columns: 100,
            terminal_status_env: Some("off"),
            ..CliOpts::piped(&home)
        },
    );
    assert_eq!(code, 0);
    assert!(
        prev_err.contains("Run `tasks cleanup --apply` to perform removals."),
        "expected TTY hint for >1 removals, got: {prev_err:?}"
    );

    // Check Pass 1 worktree ordering (alphabetical by cleaned path):
    // wt-a-ok < wt-b-dirty < wt-c-locked < wt-d-merge < wt-e-skip < wt-f-assume < wt-g-cwd < wt-h-tasklock < wt-i-shlock < wt-z-ok
    let prev_lines: Vec<&str> = prev.lines().collect();
    assert_eq!(
        prev_lines.len(),
        20,
        "expected 10 worktree lines + 10 branch lines:\n{prev}"
    );
    let wt_lines = &prev_lines[..10];
    let branch_lines = &prev_lines[10..];
    let expected_wt_order = [
        "wt-a-ok",
        "wt-b-dirty",
        "wt-c-locked",
        "wt-d-merge",
        "wt-e-skip",
        "wt-f-assume",
        "wt-g-cwd",
        "wt-h-tasklock",
        "wt-i-shlock",
        "wt-z-ok",
    ];
    for (line, dir_name) in wt_lines.iter().zip(expected_wt_order.iter()) {
        assert!(
            line.contains(dir_name),
            "expected Pass 1 line to contain {dir_name}, got: {line}\nfull:\n{prev}"
        );
    }
    // Check Pass 2 branch ordering (sorted by ref name: mix-1, mix-10, mix-2, ..., mix-9).
    let expected_branch_order = [
        "branch task/mix-1",
        "branch task/mix-10",
        "branch task/mix-2",
        "branch task/mix-3",
        "branch task/mix-4",
        "branch task/mix-5",
        "branch task/mix-6",
        "branch task/mix-7",
        "branch task/mix-8",
        "branch task/mix-9",
    ];
    for (line, want_branch) in branch_lines.iter().zip(expected_branch_order.iter()) {
        assert!(
            line.contains(want_branch),
            "expected Pass 2 line to contain {want_branch}, got: {line}\nfull:\n{prev}"
        );
    }

    // Verify specific Keep reasons in preview!
    assert!(wt_lines[0].starts_with("Would remove "));
    assert!(wt_lines[1].contains("worktree is dirty"));
    assert!(wt_lines[2].contains("not an unlocked linked task checkout"));
    assert!(wt_lines[3].contains("MERGE_HEAD"));
    assert!(wt_lines[4].contains("skip-worktree"));
    assert!(wt_lines[5].contains("assume-unchanged"));
    assert!(wt_lines[6].contains("current directory is inside this checkout"));
    assert!(wt_lines[7].contains("task is running"));
    assert!(wt_lines[8].contains("checkout is in use by tasks sh or cleanup"));
    assert!(wt_lines[9].starts_with("Would remove "));

    // Now run `--apply` from inside `wt-g-cwd`: MUST NOT abort on any ineligible item,
    // must remove tasks 1 and 2 (both worktrees and branches), keep tasks 3..=10, and exit 0!
    let (code, apply, apply_err) = invoke_cli_with(
        run_cwd,
        &["cleanup", "--apply"],
        CliOpts {
            stderr_is_tty: true,
            stderr_columns: 100,
            terminal_status_env: Some("off"),
            ..CliOpts::piped(&home)
        },
    );
    assert_eq!(code, 0);
    assert!(
        apply_err.is_empty(),
        "apply must not emit preview hint: {apply_err:?}"
    );

    assert!(!wts[0].1.exists(), "wt-z-ok (task 1) should be removed");
    assert!(!wts[1].1.exists(), "wt-a-ok (task 2) should be removed");
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/mix-1"));
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/mix-2"));

    for &(n, ref wt_path) in &wts[2..] {
        assert!(
            wt_path.exists(),
            "ineligible worktree for task {n} ({}) was unexpectedly removed!",
            wt_path.display()
        );
        assert!(
            branch_exists(&repo_dir, &home, &format!("refs/heads/task/mix-{n}")),
            "ineligible branch task/mix-{n} was unexpectedly removed!"
        );
    }

    // Verify apply output structure matches preview (only task 9's busy lock wording differs
    // between preview's `task is running` and apply's `MIX-9 already has a running agent or task operation`).
    let apply_lines: Vec<&str> = apply.lines().collect();
    assert_eq!(apply_lines.len(), 20, "got:\n{apply}");
    assert!(apply_lines[0].starts_with("Removed ") && apply_lines[0].contains("wt-a-ok"));
    assert!(apply_lines[9].starts_with("Removed ") && apply_lines[9].contains("wt-z-ok"));
    assert!(apply_lines[10] == "Removed branch task/mix-1");
    assert!(apply_lines[12] == "Removed branch task/mix-2");
    for idx in [1, 2, 3, 4, 5, 6, 8] {
        assert_eq!(
            apply_lines[idx], prev_lines[idx],
            "expected preview and apply Keep diagnostics to match at index {idx}"
        );
    }
    assert!(apply_lines[7].contains("already has a running agent or task operation"));
    assert!(apply_lines[8].contains("checkout is in use by tasks sh or cleanup"));
}

#[test]
fn cleanup_apply_real_pty_sanitizes_ansi_escapes_in_labels_and_reasons() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "PTY", Some("main"), true);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    // 1. Worktree directory containing ANSI CSI color + OSC title injection, which will be:
    //    - Kept (dirty) on task 1 -> tests BOTH label and reason sanitization!
    //    - Removed on task 2 -> tests `Removed <label>` sanitization!
    run_git(&repo_dir, &["branch", "task/pty-1", "main"]);
    let evil_dirty_wt = wt_base.join("wt-\x1b[31mred\x1b[0m-\x1b]2;pwned\x07-dirty");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            evil_dirty_wt.to_str().unwrap(),
            "task/pty-1",
        ],
    );
    fs::write(evil_dirty_wt.join("dirty.txt"), "x\n").unwrap();

    run_git(&repo_dir, &["branch", "task/pty-2", "main"]);
    let evil_clean_wt = wt_base.join("wt-\x1b[32mgreen\x1b[0m-\x1b]2;title\x07-clean");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            evil_clean_wt.to_str().unwrap(),
            "task/pty-2",
        ],
    );

    let (code, pty_out, pty_err) = run_tasks_stdout_pty(
        &repo_dir,
        &home,
        &["cleanup", "--apply"],
        PtyRunConfig {
            rows: 24,
            cols: 120,
            disable_onlcr: false,
            term: None,
            extra_env: &[("TASKS_TERMINAL_STATUS", "off")],
            remove_env: &[],
        },
    );
    assert_eq!(code, 0, "out={pty_out:?}, err={pty_err:?}");
    assert!(
        !pty_out.contains('\x1b') && !pty_out.contains('\x07'),
        "PTY output must strip all ANSI escape and BEL bytes:\n{pty_out:?}"
    );
    assert!(
        pty_out.contains("Keep ")
            && pty_out.contains("wt-red--dirty")
            && pty_out.contains("worktree is dirty"),
        "expected sanitized Keep line for dirty worktree, got:\n{pty_out}"
    );
    assert!(
        pty_out.contains("Removed ") && pty_out.contains("wt-green--clean"),
        "expected sanitized Removed line for clean worktree, got:\n{pty_out}"
    );
    assert!(
        pty_out.contains("Keep branch task/pty-1: still checked out at")
            && pty_out.contains("wt-red--dirty"),
        "expected sanitized branch Keep line, got:\n{pty_out}"
    );
    assert!(
        pty_out.contains("Removed branch task/pty-2\n"),
        "expected Removed branch task/pty-2, got:\n{pty_out}"
    );
    assert!(evil_dirty_wt.exists());
    assert!(!evil_clean_wt.exists());
}

#[test]
fn cleanup_unchecked_out_destination_honors_onbranch_attributes_file_and_ignores_caller_worktree_config()
 {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "ATT", Some("main"), true);

    // Create task 1 targeting an unchecked-out branch `feat`.
    run_git(&repo_dir, &["branch", "feat", "main"]);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Unchecked-out attrs",
            "--topic",
            "feat",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "create failed: {err}");

    // Create squashed commits on unchecked-out `feat` and `task/att-1` modifying `notes.txt`
    // identically (non-ancestor so cleanup must run `merge_would_keep_tree(..., false)`).
    run_git(&repo_dir, &["checkout", "-b", "task/att-1", "feat"]);
    fs::write(repo_dir.join("notes.txt"), "squashed\n").unwrap();
    run_git(&repo_dir, &["add", "notes.txt"]);
    run_git(&repo_dir, &["commit", "-m", "task change"]);

    run_git(&repo_dir, &["checkout", "feat"]);
    fs::write(repo_dir.join("notes.txt"), "squashed\n").unwrap();
    run_git(&repo_dir, &["add", "notes.txt"]);
    run_git(&repo_dir, &["commit", "-m", "squash into feat"]);

    // Switch primary checkout back to `main` so `feat` is NOT checked out anywhere!
    run_git(&repo_dir, &["checkout", "main"]);

    // Enable worktreeConfig and configure caller `--worktree core.attributesFile` +
    // `[includeIf "onbranch:main"]` `core.attributesFile` with `*.txt merge=union`.
    // Neither may leak into the unchecked-out `feat` target!
    run_git(&repo_dir, &["config", "extensions.worktreeConfig", "true"]);
    let caller_attrs = repo_dir.join(".git/caller-attrs");
    fs::write(&caller_attrs, "*.txt merge=union\n").unwrap();
    run_git(
        &repo_dir,
        &[
            "config",
            "--worktree",
            "core.attributesFile",
            caller_attrs.to_str().unwrap(),
        ],
    );
    let main_attrs = repo_dir.join(".git/main-attrs");
    fs::write(&main_attrs, "*.txt merge=union\n").unwrap();
    fs::write(
        repo_dir.join(".git/main-policy"),
        format!("[core]\n\tattributesFile = {}\n", main_attrs.display()),
    )
    .unwrap();
    run_git(
        &repo_dir,
        &["config", "includeIf.onbranch:main.path", "main-policy"],
    );

    let (code, prev_isolated, prev_err) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(code, 0, "err={prev_err}");
    assert!(
        prev_isolated.contains("Would remove branch task/att-1\n"),
        "caller --worktree and onbranch:main core.attributesFile must NOT leak into unchecked-out feat; got:\n{prev_isolated}"
    );

    // Now add `[includeIf "onbranch:feat"]` `core.attributesFile` with `*.txt merge=union`
    // and verify unchecked-out cleanup honors it fail-closed!
    let feat_attrs = repo_dir.join(".git/feat-attrs");
    fs::write(&feat_attrs, "*.txt merge=union\n").unwrap();
    fs::write(
        repo_dir.join(".git/feat-policy"),
        format!("[core]\n\tattributesFile = {}\n", feat_attrs.display()),
    )
    .unwrap();
    run_git(
        &repo_dir,
        &["config", "includeIf.onbranch:feat.path", "feat-policy"],
    );

    let (code, prev_blocked, prev_err) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(code, 0, "err={prev_err}");
    assert!(
        prev_blocked.contains(
            "Keep branch task/att-1: unsupported cleanup merge attribute at 'notes.txt'\n"
        ),
        "expected onbranch:feat core.attributesFile to fail closed, got:\n{prev_blocked}"
    );

    let (code, apply_blocked, apply_err) =
        invoke_cli(&repo_dir, &home, &["cleanup", "1", "--apply"]);
    assert_eq!(code, 0, "err={apply_err}");
    assert_eq!(apply_blocked, prev_blocked);
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/att-1"));

    // Clear `feat-policy` while keeping caller `--worktree core.attributesFile`:
    // cleanup --apply must now remove `task/att-1` cleanly!
    fs::write(repo_dir.join(".git/feat-policy"), "").unwrap();
    let (code, apply_ok, apply_err) = invoke_cli(&repo_dir, &home, &["cleanup", "1", "--apply"]);
    assert_eq!(code, 0, "err={apply_err}");
    assert!(
        apply_ok.contains("Removed branch task/att-1\n"),
        "expected branch removal once feat-policy cleared, got:\n{apply_ok}"
    );
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/att-1"));
}

#[test]
fn cleanup_shallow_repo_with_invalid_worktree_prefers_invalid_worktree_reason() {
    let tmp = TempDir::new().unwrap();
    let origin = tmp.path().join("origin");
    fs::create_dir(&origin).unwrap();
    run_git(&origin, &["init", "-b", "main"]);
    run_git(&origin, &["config", "user.name", "Test User"]);
    run_git(&origin, &["config", "user.email", "test@example.invalid"]);
    fs::write(origin.join("f.txt"), "v1\n").unwrap();
    run_git(&origin, &["add", "f.txt"]);
    run_git(&origin, &["commit", "-m", "c1"]);
    run_git(&origin, &["checkout", "-b", "task/shl-1", "main"]);
    fs::write(origin.join("f.txt"), "v2\n").unwrap();
    run_git(&origin, &["add", "f.txt"]);
    run_git(&origin, &["commit", "-m", "task"]);
    run_git(&origin, &["checkout", "main"]);
    fs::write(origin.join("f.txt"), "v2\n").unwrap();
    run_git(&origin, &["add", "f.txt"]);
    run_git(&origin, &["commit", "-m", "squash"]);

    let shallow = tmp.path().join("shallow");
    let origin_url = format!("file://{}", origin.display());
    run_git(
        tmp.path(),
        &[
            "clone",
            "--depth=1",
            "--no-single-branch",
            &origin_url,
            shallow.to_str().unwrap(),
        ],
    );
    run_git(&shallow, &["branch", "task/shl-1", "origin/task/shl-1"]);

    let shl_home = tmp.path().join("home");
    fs::create_dir(&shl_home).unwrap();
    let shl_env = clean_env(&shl_home);
    let shl_opened = open_fail_closed(&shallow, &shl_env, &OpenHooks::default()).unwrap();
    TaskStore::init(
        &shl_opened,
        &shl_env,
        "SHL",
        Some("main"),
        &test_sig_env(),
        true,
    )
    .unwrap();
    drop(shl_opened);

    // Register a linked worktree and delete its directory so it becomes an invalid missing worktree.
    let missing_wt = tmp.path().join("wt-missing");
    run_git(
        &shallow,
        &[
            "worktree",
            "add",
            "--detach",
            missing_wt.to_str().unwrap(),
            "main",
        ],
    );
    fs::remove_dir_all(&missing_wt).unwrap();

    // In a shallow repo with an invalid missing worktree, cleanup must report the
    // invalid-worktree reason first, NOT the shallow-history reason.
    let (code, prev, prev_err) = invoke_cli(&shallow, &shl_home, &["cleanup", "1"]);
    assert_eq!(code, 0, "err={prev_err}");
    assert!(
        prev.contains("Keep branch task/shl-1: cannot locate main with invalid checkout "),
        "expected invalid-worktree reason before shallow-history reason, got:\n{prev}"
    );
    assert!(
        !prev.contains("cannot simulate cleanup merge with shallow history"),
        "must not report shallow-history reason ahead of invalid worktree:\n{prev}"
    );

    let (code, apply, apply_err) = invoke_cli(&shallow, &shl_home, &["cleanup", "1", "--apply"]);
    assert_eq!(code, 0, "err={apply_err}");
    assert_eq!(apply, prev);
    assert!(branch_exists(&shallow, &shl_home, "refs/heads/task/shl-1"));

    // Once the invalid worktree registration is removed, shallow-history is reported.
    fs::remove_dir_all(shallow.join(".git/worktrees/wt-missing")).unwrap();
    let (code, after_prune, err_after) = invoke_cli(&shallow, &shl_home, &["cleanup", "1"]);
    assert_eq!(code, 0, "err={err_after}");
    assert!(
        after_prune
            .contains("Keep branch task/shl-1: cannot simulate cleanup merge with shallow history"),
        "expected shallow-history reason once invalid worktree is gone, got:\n{after_prune}"
    );
}

#[test]
fn cleanup_cwd_guard_and_piped_vs_tty_preview_hint() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "TST", Some("main"), true);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Task One", "--body", "Details"],
    );
    assert_eq!(code, 0, "{err}");

    run_git(&repo_dir, &["branch", "task/tst-1", "main"]);
    let wt = fs::canonicalize(tmp.path()).unwrap().join("wt-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt.to_str().unwrap(), "task/tst-1"],
    );

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    let mut preview_out = Vec::new();
    let preview_removals = run_cleanup(
        &repo_dir,
        &opened,
        &env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        Some(1),
        false,
        &test_sig_env(),
        &mut preview_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let preview_str = String::from_utf8(preview_out).unwrap();
    assert_eq!(preview_removals, 2, "got: {preview_str}");
    assert!(
        preview_str.contains("Would remove branch task/tst-1"),
        "got: {preview_str}"
    );

    // Running apply with cwd inside `wt` refuses removing the worktree and keeps the branch.
    let mut out_buf = Vec::new();
    apply_cleanup(
        &wt,
        &opened,
        &env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        Some(1),
        &test_sig_env(),
        &mut out_buf,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let out_str = String::from_utf8(out_buf).unwrap();
    assert!(
        out_str.contains("current directory is inside this checkout"),
        "got: {out_str}"
    );
    assert!(
        out_str.contains("Keep branch task/tst-1: still checked out at"),
        "got: {out_str}"
    );
    assert!(wt.exists(), "worktree must be kept when cwd is inside it");

    // Piped preview prints `Would remove` lines with no TTY hint on stderr.
    let (code, out, err) = invoke_cli(&repo_dir, &home, &["cleanup", "1"]);
    assert_eq!(code, 0);
    assert!(
        out.contains("Would remove branch task/tst-1"),
        "expected cleanup preview output, got: {out}"
    );
    assert!(
        err.is_empty(),
        "piped cleanup preview must not emit TTY hint, got: {err}"
    );

    // TTY preview emits the `--apply` hint on stderr.
    let (code_tty, out_tty, err_tty) = invoke_cli_with(
        &repo_dir,
        &["cleanup", "1"],
        CliOpts {
            stdout_is_tty: true,
            stderr_is_tty: true,
            stdout_columns: 100,
            stderr_columns: 100,
            terminal_status_env: Some("off"),
            ..CliOpts::piped(&home)
        },
    );
    assert_eq!(code_tty, 0);
    assert!(out_tty.contains("Would remove branch task/tst-1"));
    assert!(
        err_tty.contains("Run `tasks cleanup --apply` to perform removals."),
        "expected --apply hint on TTY stderr, got: {err_tty}"
    );
}

#[test]
fn create_rejects_reserved_topic_and_cleanup_protects_committed_task_topic() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "FIX", Some("main"), true);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Target branch", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");
    run_git(&repo_dir, &["branch", "task/fix-1", "main"]);

    // `create --topic task/...` is rejected with exit code 2.
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Child on task/fix-1",
            "--topic",
            "task/fix-1",
            "--body",
            "Body",
        ],
    );
    assert_eq!(
        code, 2,
        "reserved task/ topic should fail with exit 2: {err}"
    );
    assert!(err.contains("reserved task/"), "got: {err}");

    // A pre-existing committed ticket with `Topic: task/fix-1` still protects the branch.
    let tasks_wt = repo_dir.join("tasks");
    fs::write(
        tasks_wt.join("FIX-2 Child on task\u{2215}fix-1.md"),
        "# FIX-2: Child on task/fix-1\n\nStatus: open\nTopic: task/fix-1\n\n## Description\n\nBody\n",
    )
    .unwrap();
    run_git(&tasks_wt, &["add", "FIX-2 Child on task\u{2215}fix-1.md"]);
    run_git(&tasks_wt, &["commit", "-m", "add child topic task"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let mut protected_out = Vec::new();
    let protected_removals = run_cleanup(
        &repo_dir,
        &opened,
        &env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        Some(1),
        false,
        &test_sig_env(),
        &mut protected_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let protected_str = String::from_utf8(protected_out).unwrap();
    assert_eq!(
        protected_removals, 0,
        "branch referenced as Topic: must not be eligible for cleanup! got: {protected_str}"
    );
    assert!(
        protected_str.contains("branch is the recorded destination for FIX-2"),
        "got: {protected_str}"
    );
}

#[test]
fn cleanup_apply_refuses_toctou_unmerged_commits_after_preview() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "FIX", Some("main"), true);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "TOCTOU branch", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");
    run_git(&repo_dir, &["branch", "task/fix-1", "main"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    // Preview sees an integrated branch eligible for removal.
    let mut preview_out = Vec::new();
    let preview_removals = run_cleanup(
        &repo_dir,
        &opened,
        &env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        Some(1),
        false,
        &test_sig_env(),
        &mut preview_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let preview_str = String::from_utf8(preview_out).unwrap();
    assert_eq!(preview_removals, 1, "got: {preview_str}");
    assert!(
        preview_str.contains("Would remove branch task/fix-1"),
        "got: {preview_str}"
    );

    // Advance `task/fix-1` with unmerged work between preview and apply.
    let wt = fs::canonicalize(tmp.path()).unwrap().join("wt-fix-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt.to_str().unwrap(), "task/fix-1"],
    );
    fs::write(wt.join("unmerged.txt"), "precious\n").unwrap();
    run_git(&wt, &["add", "unmerged.txt"]);
    run_git(&wt, &["commit", "-m", "new work after preview"]);

    // Apply must re-verify and refuse deleting the branch.
    let mut out_buf = Vec::new();
    apply_cleanup(
        &repo_dir,
        &opened,
        &env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        Some(1),
        &test_sig_env(),
        &mut out_buf,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let toctou_out = String::from_utf8(out_buf).unwrap();
    assert!(
        toctou_out.contains("Keep branch task/fix-1: branch is not merged into local main"),
        "expected TOCTOU Keep refusal, got: {toctou_out}"
    );
    assert!(
        reference_exact(&opened, "refs/heads/task/fix-1").is_ok(),
        "branch with unmerged work was deleted!"
    );
}

#[test]
fn cleanup_blocks_intent_to_add_and_nested_uppercase_dot_git_in_preview_and_apply() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "ITA", Some("main"), true);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    fs::write(repo_dir.join(".gitignore"), "ignored-dir/\n").unwrap();
    run_git(&repo_dir, &["add", ".gitignore"]);
    run_git(&repo_dir, &["commit", "-m", "add gitignore"]);

    // 1. Merged task worktree with a `git add -N` file must be kept in preview and `--apply`.
    run_git(&repo_dir, &["branch", "task/ita-1", "main"]);
    let wt1 = wt_base.join("wt-ita-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt1.to_str().unwrap(), "task/ita-1"],
    );
    let intent_file = wt1.join("draft.txt");
    fs::write(&intent_file, "uncommitted intent-to-add\n").unwrap();
    run_git(&wt1, &["add", "-N", "draft.txt"]);

    // 2. Merged task worktree with a gitignored nested `.GIT` repo must be kept in preview and `--apply`.
    run_git(&repo_dir, &["branch", "task/ita-2", "main"]);
    let wt2 = wt_base.join("wt-ita-2");
    run_git(
        &repo_dir,
        &["worktree", "add", wt2.to_str().unwrap(), "task/ita-2"],
    );
    let nested_repo = wt2.join("ignored-dir/nested");
    fs::create_dir_all(nested_repo.join(".GIT")).unwrap();
    fs::write(nested_repo.join(".GIT/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(nested_repo.join("keep.txt"), "precious\n").unwrap();

    let (code, prev, _) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0);
    for want in [
        format!("Keep {}: worktree is dirty:", wt1.display()),
        format!(
            "Keep {}: nested Git repository at {}\n",
            wt2.display(),
            nested_repo.display()
        ),
        format!(
            "Keep branch task/ita-1: still checked out at {}\n",
            wt1.display()
        ),
        format!(
            "Keep branch task/ita-2: still checked out at {}\n",
            wt2.display()
        ),
    ] {
        assert!(prev.contains(&want), "missing {want:?} in preview:\n{prev}");
    }

    let (code, apply, _) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0);
    assert_eq!(apply, prev);
    assert!(wt1.exists(), "worktree with git add -N must be preserved");
    assert_eq!(
        fs::read_to_string(&intent_file).unwrap(),
        "uncommitted intent-to-add\n"
    );
    assert!(wt2.exists(), "worktree with nested .GIT must be preserved");
    assert!(nested_repo.join(".GIT").exists());
    assert_eq!(
        fs::read_to_string(nested_repo.join("keep.txt")).unwrap(),
        "precious\n"
    );
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/ita-1"));
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/ita-2"));
}

fn assert_cleanup_refuses_criss_cross_unmerged_branches(main_lca_newer: bool) {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "XCL", Some("main"), true);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    // Task 1 targets checked-out `main` (with a linked worktree).
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Checked-out dest", "--body", "b"],
    );
    assert_eq!(code, 0, "create 1 failed: {err}");

    // Task 2 targets unchecked-out topic `feat` (branch only).
    run_git(&repo_dir, &["branch", "feat", "main"]);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &[
            "create",
            "Unchecked-out dest",
            "--topic",
            "feat",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "create 2 failed: {err}");

    let (b_main, b_task1, m_main, m_task1) =
        build_criss_cross_history(&repo_dir, "main", "task/xcl-1", main_lca_newer);
    let (_, _, m_feat, m_task2) =
        build_criss_cross_history(&repo_dir, "feat", "task/xcl-2", main_lca_newer);
    run_git(&repo_dir, &["checkout", "main"]);
    run_git(&repo_dir, &["reset", "--hard", &m_main.to_string()]);

    let wt1 = wt_base.join("wt-xcl-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt1.to_str().unwrap(), "task/xcl-1"],
    );

    // Verify both LCAs exist and single `merge_base` flips across orderings.
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let bases1: Vec<_> = opened
        .repo
        .merge_bases_many(m_main, &[m_task1])
        .unwrap()
        .into_iter()
        .map(|id| id.detach())
        .collect();
    assert_eq!(bases1.len(), 2);
    assert_eq!(
        opened
            .repo
            .merge_base(m_main, m_task1)
            .unwrap()
            .unwrap()
            .detach(),
        if main_lca_newer { b_main } else { b_task1 }
    );
    assert_eq!(
        opened
            .repo
            .merge_bases_many(m_feat, &[m_task2])
            .unwrap()
            .len(),
        2
    );
    drop(opened);

    // Both preview and `--apply` must keep the worktree and both unmerged branches!
    let (code, prev, prev_err) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0, "preview err={prev_err}");
    for want in [
        format!(
            "Keep {}: cannot simulate cleanup merge with multiple merge bases\n",
            wt1.display()
        ),
        "Keep branch task/xcl-1: cannot simulate cleanup merge with multiple merge bases\n"
            .to_string(),
        "Keep branch task/xcl-2: cannot simulate cleanup merge with multiple merge bases\n"
            .to_string(),
    ] {
        assert!(
            prev.contains(&want),
            "main_lca_newer={main_lca_newer} missing {want:?} in preview:\n{prev}"
        );
    }

    let (code, apply, apply_err) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "apply err={apply_err}");
    assert_eq!(apply, prev);
    assert!(
        wt1.exists(),
        "unmerged criss-cross worktree must not be deleted (main_lca_newer={main_lca_newer})"
    );
    assert!(
        branch_exists(&repo_dir, &home, "refs/heads/task/xcl-1"),
        "unmerged criss-cross branch task/xcl-1 must not be deleted (main_lca_newer={main_lca_newer})"
    );
    assert!(
        branch_exists(&repo_dir, &home, "refs/heads/task/xcl-2"),
        "unmerged criss-cross branch task/xcl-2 must not be deleted (main_lca_newer={main_lca_newer})"
    );

    // Once task/xcl-1 is actually merged into main (so it is a true ancestor),
    // cleanup --apply removes its worktree and branch cleanly.
    run_git(
        &repo_dir,
        &["merge", "-s", "ours", "--no-edit", "task/xcl-1"],
    );
    let (code, after_merge, err) = invoke_cli(&repo_dir, &home, &["cleanup", "1", "--apply"]);
    assert_eq!(code, 0, "err={err}");
    assert!(
        after_merge.contains(&format!("Removed {}\n", wt1.display())),
        "got:\n{after_merge}"
    );
    assert!(
        after_merge.contains("Removed branch task/xcl-1\n"),
        "got:\n{after_merge}"
    );
    assert!(!wt1.exists());
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/xcl-1"));
    // Task 2 is still unmerged and must remain intact.
    assert!(branch_exists(&repo_dir, &home, "refs/heads/task/xcl-2"));
}

#[test]
fn cleanup_refuses_criss_cross_unmerged_branches_when_main_lca_newer() {
    assert_cleanup_refuses_criss_cross_unmerged_branches(true);
}

#[test]
fn cleanup_refuses_criss_cross_unmerged_branches_when_task_lca_newer() {
    assert_cleanup_refuses_criss_cross_unmerged_branches(false);
}

#[test]
fn cleanup_refuses_worktree_whose_git_file_disappears_after_listing() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "CLN", Some("main"), true);
    fs::write(repo_dir.join(".gitignore"), ".agent-worktrees/\n").unwrap();
    run_git(&repo_dir, &["add", ".gitignore"]);
    run_git(&repo_dir, &["commit", "-m", "ignore agent worktrees"]);

    for title in ["First task", "Second task"] {
        let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", title, "--body", "b"]);
        assert_eq!(code, 0, "create failed: {err}");
    }

    let wt_parent = repo_dir.join(".agent-worktrees");
    fs::create_dir_all(&wt_parent).unwrap();
    let wt1 = wt_parent.join("a-wt1");
    let wt2 = wt_parent.join("b-wt2");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/cln-1",
            wt1.to_str().unwrap(),
            "main",
        ],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/cln-2",
            wt2.to_str().unwrap(),
            "main",
        ],
    );

    // Untracked file inside `wt2` that is ignored by the primary repo's
    // `.gitignore` (`.agent-worktrees/`). Without post-reopen `git_dir`
    // verification, removing `wt2/.git` and pointing primary `HEAD` to
    // `refs/heads/task/cln-2` would cause `clean_merged_worktree` to audit the
    // clean primary checkout and pass its `git_dir` into `remove_worktree_with_cwd`,
    // destroying `wt2` and `keep-me.txt`.
    let keep_file = wt2.join("keep-me.txt");
    fs::write(&keep_file, "preserve me\n").unwrap();
    let wt2_gitfile = fs::read(wt2.join(".git")).unwrap();

    let env = clean_env(&home);
    let sig_env = test_sig_env();
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // 1. Preview mode: after `a-wt1` completes, remove `b-wt2/.git` and point
    //    primary HEAD at `refs/heads/task/cln-2` so `read_head(&wt_open)` still
    //    matches `entry.head` while `wt_open.git_dir != entry.git_dir`.
    let mut prev_out = TriggerWriter::new("Would remove .agent-worktrees/a-wt1\n", || {
        fs::remove_file(wt2.join(".git")).unwrap();
        fs::write(repo_dir.join(".git/HEAD"), "ref: refs/heads/task/cln-2\n").unwrap();
    });
    run_cleanup(
        &repo_dir,
        &opened,
        &env,
        "CLN",
        "task/",
        None,
        false,
        &sig_env,
        &mut prev_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    assert!(
        prev_out.fired(),
        "expected mutation hook to run after a-wt1"
    );
    let prev_text = prev_out.into_string();
    assert!(
        prev_text
            .contains("Keep .agent-worktrees/b-wt2: worktree Git-directory identity changed\n"),
        "expected preview to reject wt2 after git_dir identity mismatch, got:\n{prev_text}"
    );

    // 2. Apply mode: restore `wt2/.git` and primary HEAD, then repeat the exact
    //    mid-cleanup swap and confirm `apply_cleanup` keeps `wt2` and `keep-me.txt`.
    fs::write(wt2.join(".git"), &wt2_gitfile).unwrap();
    fs::write(repo_dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let opened_apply = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let mut apply_out = TriggerWriter::new("Removed .agent-worktrees/a-wt1\n", || {
        fs::remove_file(wt2.join(".git")).unwrap();
        fs::write(repo_dir.join(".git/HEAD"), "ref: refs/heads/task/cln-2\n").unwrap();
    });
    apply_cleanup(
        &repo_dir,
        &opened_apply,
        &env,
        "CLN",
        "task/",
        None,
        &sig_env,
        &mut apply_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    assert!(
        apply_out.fired(),
        "expected mutation hook to run after a-wt1"
    );
    let apply_text = apply_out.into_string();
    assert!(
        apply_text
            .contains("Keep .agent-worktrees/b-wt2: worktree Git-directory identity changed\n"),
        "expected apply to reject wt2 after git_dir identity mismatch, got:\n{apply_text}"
    );
    assert!(wt2.is_dir(), "wt2 directory must be preserved");
    assert_eq!(
        fs::read_to_string(&keep_file).unwrap(),
        "preserve me\n",
        "untracked file inside wt2 must not be destroyed"
    );
}

#[test]
fn cleanup_refuses_destination_worktree_whose_git_file_disappears_after_listing() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "DST", Some("main"), true);
    fs::write(repo_dir.join(".gitignore"), ".agent-worktrees/\n").unwrap();
    run_git(&repo_dir, &["add", ".gitignore"]);
    run_git(&repo_dir, &["commit", "-m", "ignore agent worktrees"]);

    // Create task 1 targeting `main` and task 2 targeting topic `feat`.
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", "Main task", "--body", "b"]);
    assert_eq!(code, 0, "create 1 failed: {err}");
    run_git(&repo_dir, &["branch", "feat", "main"]);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Topic task", "--topic", "feat", "--body", "b"],
    );
    assert_eq!(code, 0, "create 2 failed: {err}");

    let wt_parent = repo_dir.join(".agent-worktrees");
    fs::create_dir_all(&wt_parent).unwrap();
    let wt1 = wt_parent.join("a-wt1");
    let wt2 = wt_parent.join("b-wt2");
    let dest_wt = wt_parent.join("dest-feat");

    // Make `task/dst-2` a non-ancestor commit whose tree matches `feat` (squash
    // merge), forcing `check_cleanup_tree_integrated` to re-open `dest_wt`.
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/dst-2",
            wt2.to_str().unwrap(),
            "feat",
        ],
    );
    fs::write(wt2.join("squash.txt"), "integrated\n").unwrap();
    run_git(&wt2, &["add", "squash.txt"]);
    run_git(&wt2, &["commit", "-m", "task 2 change"]);

    run_git(
        &repo_dir,
        &["worktree", "add", dest_wt.to_str().unwrap(), "feat"],
    );
    fs::write(dest_wt.join("squash.txt"), "integrated\n").unwrap();
    run_git(&dest_wt, &["add", "squash.txt"]);
    run_git(&dest_wt, &["commit", "-m", "squash task 2 into feat"]);

    // Fast-forward `main` to `feat` so the primary checkout is clean at `feat`'s
    // commit, and create `a-wt1` merged into `main`.
    run_git(&repo_dir, &["merge", "--ff-only", "feat"]);
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/dst-1",
            wt1.to_str().unwrap(),
            "main",
        ],
    );

    let env = clean_env(&home);
    let sig_env = test_sig_env();
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // After `a-wt1` is evaluated in preview, remove `dest_wt/.git` and point
    // primary `HEAD` at `refs/heads/feat` so `read_head(&dest_open)` still sees
    // `feat` at `dest_tip` while `dest_open.git_dir != entry.git_dir`.
    let mut prev_out = TriggerWriter::new("Would remove .agent-worktrees/a-wt1\n", || {
        fs::remove_file(dest_wt.join(".git")).unwrap();
        fs::write(repo_dir.join(".git/HEAD"), "ref: refs/heads/feat\n").unwrap();
    });
    run_cleanup(
        &repo_dir,
        &opened,
        &env,
        "DST",
        "task/",
        None,
        false,
        &sig_env,
        &mut prev_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    assert!(
        prev_out.fired(),
        "expected mutation hook to run after a-wt1"
    );
    let prev_text = prev_out.into_string();
    assert!(
        prev_text.contains("Keep .agent-worktrees/b-wt2: local feat changed during cleanup\n"),
        "expected wt2 to fail closed when dest_wt git_dir identity changes, got:\n{prev_text}"
    );
    assert!(
        prev_text.contains("Keep branch task/dst-2: local feat changed during cleanup\n"),
        "expected task/dst-2 branch to fail closed when dest_wt git_dir identity changes, got:\n{prev_text}"
    );
}

#[test]
fn cleanup_apply_waits_for_transient_metadata_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "WAIT", Some("main"), true);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    // Task 1: merged linked worktree + branch (exercises `clean_merged_worktree`).
    let wt1 = wt_base.join("wt-wait-1");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/wait-1",
            wt1.to_str().unwrap(),
            "main",
        ],
    );
    // Task 2: merged branch only (exercises Pass 2 `run_apply_branch_pass`).
    run_git(&repo_dir, &["branch", "task/wait-2", "main"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let merge_lock_path = state_dir.join("merge.lock");
    let meta_lock_path = metadata_lock_path(&opened.common_dir);

    // 1. `clean_merged_worktree` waits for a transiently held `metadata_lock_path`
    //    rather than skipping immediately with `resource busy`.
    let held_meta = StateLock::try_exclusive(&meta_lock_path).unwrap();
    let mut child = ChildGuard::new(
        tasks_cmd(&repo_dir, &home)
            .args(["cleanup", "1", "--apply"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tasks cleanup 1 --apply"),
    );
    wait_until(
        Duration::from_secs(15),
        "cleanup 1 acquiring merge.lock while blocked on metadata_lock",
        || {
            if let Some(status) = child
                .try_wait()
                .expect("try_wait tasks cleanup 1 while waiting for merge.lock")
            {
                panic!("cleanup 1 exited early ({status}) before acquiring merge.lock");
            }
            probe_lock_held(&merge_lock_path).unwrap_or(false)
        },
    );
    assert!(
        wt1.exists(),
        "wt1 must not be removed while metadata_lock is held"
    );
    assert!(
        probe_lock_held(&merge_lock_path).unwrap(),
        "cleanup 1 must stay blocked on metadata_lock instead of failing with resource busy"
    );
    let early_exit = child
        .try_wait()
        .expect("check cleanup 1 child liveness before releasing metadata_lock");
    assert!(
        early_exit.is_none(),
        "cleanup 1 exited early while metadata_lock was still held: {early_exit:?}"
    );
    drop(held_meta);

    let out = child
        .wait_with_output()
        .expect("wait for tasks cleanup 1 --apply");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "cleanup 1 --apply failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        stdout.contains(&format!("Removed {}\n", wt1.display()))
            && stdout.contains("Removed branch task/wait-1\n"),
        "expected worktree and branch removal, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("Keep ") && !stdout.contains("resource busy"),
        "cleanup 1 should not skip with resource busy:\n{stdout}"
    );
    assert!(!wt1.exists(), "wt1 should be removed");
    assert!(
        !branch_exists(&repo_dir, &home, "refs/heads/task/wait-1"),
        "task/wait-1 should be removed"
    );

    // 2. Pass 2 (`run_apply_branch_pass`) waits for a transiently held `metadata_lock_path`
    //    rather than skipping immediately with `resource busy`.
    let task_lock_2 = task_lock_path(&state_dir, "WAIT", 2);
    let held_meta = StateLock::try_exclusive(&meta_lock_path).unwrap();
    let mut child = ChildGuard::new(
        tasks_cmd(&repo_dir, &home)
            .args(["cleanup", "2", "--apply"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tasks cleanup 2 --apply"),
    );
    wait_until(
        Duration::from_secs(15),
        "cleanup 2 acquiring task lock while blocked on metadata_lock",
        || {
            if let Some(status) = child
                .try_wait()
                .expect("try_wait tasks cleanup 2 while waiting for task lock")
            {
                panic!("cleanup 2 exited early ({status}) before acquiring task lock");
            }
            probe_lock_held(&task_lock_2).unwrap_or(false)
        },
    );
    assert!(
        branch_exists(&repo_dir, &home, "refs/heads/task/wait-2"),
        "task/wait-2 must not be removed while metadata_lock is held"
    );
    assert!(
        probe_lock_held(&task_lock_2).unwrap(),
        "cleanup 2 must stay blocked on metadata_lock instead of failing with resource busy"
    );
    let early_exit = child
        .try_wait()
        .expect("check cleanup 2 child liveness before releasing metadata_lock");
    assert!(
        early_exit.is_none(),
        "cleanup 2 exited early while metadata_lock was still held: {early_exit:?}"
    );
    drop(held_meta);

    let out = child
        .wait_with_output()
        .expect("wait for tasks cleanup 2 --apply");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "cleanup 2 --apply failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        stdout.contains("Removed branch task/wait-2\n"),
        "expected branch removal, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("Keep ") && !stdout.contains("resource busy"),
        "cleanup 2 should not skip with resource busy:\n{stdout}"
    );
    assert!(
        !branch_exists(&repo_dir, &home, "refs/heads/task/wait-2"),
        "task/wait-2 should be removed"
    );
}

fn init_toctou_repo(tmp: &TempDir) -> (PathBuf, PathBuf, PathBuf) {
    let (repo_dir, home) = init_tasks_repo_with(tmp, "TOCTOU", Some("main"), true);
    let tasks_wt = repo_dir.join("tasks");

    // Create an unmerged `other` branch so retargeting a candidate to `Topic: other`
    // would change its destination without touching `refs/heads/tasks`.
    run_git(&repo_dir, &["checkout", "-b", "other", "main"]);
    fs::write(repo_dir.join("other.txt"), "diverged\n").unwrap();
    run_git(&repo_dir, &["add", "other.txt"]);
    run_git(&repo_dir, &["commit", "-m", "other commit"]);
    run_git(&repo_dir, &["checkout", "main"]);

    (repo_dir, home, tasks_wt)
}

/// Synchronize `tasks cleanup <task_number> --apply` deterministically on
/// `merge.lock` (acquired only after `select_destination` succeeds) while
/// holding `metadata_lock`, invoke `mutate_under_lock`, release
/// `metadata_lock`, and assert the worktree and branch are kept for uncommitted
/// changes.
fn assert_worktree_cleanup_re_verifies_ticket_under_lock(
    repo_dir: &Path,
    home: &Path,
    wt: &Path,
    task_number: usize,
    branch_short: &str,
    mutate_under_lock: impl FnOnce(),
) {
    let env = clean_env(home);
    let opened = open_fail_closed(repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let merge_lock_path = state_dir.join("merge.lock");
    let meta_lock_path = metadata_lock_path(&opened.common_dir);

    let held_meta = StateLock::try_exclusive(&meta_lock_path).unwrap();
    let num_arg = task_number.to_string();
    let mut child = ChildGuard::new(
        tasks_cmd(repo_dir, home)
            .args(["cleanup", &num_arg, "--apply"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tasks cleanup --apply"),
    );
    wait_until(
        Duration::from_secs(15),
        &format!("cleanup {task_number} holding merge.lock while blocked on metadata_lock"),
        || {
            if let Some(status) = child
                .try_wait()
                .expect("try_wait tasks cleanup while waiting for merge.lock")
            {
                panic!("cleanup {task_number} exited early ({status}) before acquiring merge.lock");
            }
            probe_lock_held(&merge_lock_path).unwrap_or(false)
        },
    );
    mutate_under_lock();
    assert!(
        probe_lock_held(&merge_lock_path).unwrap(),
        "cleanup {task_number} should remain blocked on metadata_lock until released"
    );
    let early_exit = child
        .try_wait()
        .expect("check cleanup child liveness before releasing metadata_lock");
    assert!(
        early_exit.is_none(),
        "cleanup {task_number} exited early while metadata_lock was still held: {early_exit:?}"
    );
    drop(held_meta);

    let out = child
        .wait_with_output()
        .expect("wait for tasks cleanup --apply");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "cleanup {task_number} --apply failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        stdout.contains(&format!("Keep {}: ", wt.display()))
            && stdout.contains("uncommitted changes")
            && stdout.contains(&format!("Keep branch {branch_short}: ")),
        "expected worktree and branch to be kept for uncommitted changes, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("Removed "),
        "candidate must not be removed when ticket became dirty:\n{stdout}"
    );
    assert!(wt.exists(), "worktree {} must be preserved", wt.display());
    assert!(
        branch_exists(repo_dir, home, &format!("refs/heads/{branch_short}")),
        "{branch_short} must be preserved"
    );
}

#[test]
fn cleanup_apply_worktree_re_verifies_dirty_ticket_under_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home, tasks_wt) = init_toctou_repo(&tmp);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Worktree candidate", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");
    let wt1 = wt_base.join("wt-toctou-1");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/toctou-1",
            wt1.to_str().unwrap(),
            "main",
        ],
    );

    // Introduce an uncommitted `Topic: other` edit on TOCTOU-1 after
    // `select_destination` has already succeeded and `clean_merged_worktree`
    // holds `merge.lock` waiting on `metadata_lock`.
    assert_worktree_cleanup_re_verifies_ticket_under_lock(
        &repo_dir,
        &home,
        &wt1,
        1,
        "task/toctou-1",
        || {
            fs::write(
                tasks_wt.join("TOCTOU-1 Worktree candidate.md"),
                "# TOCTOU-1: Worktree candidate\n\nStatus: open\nTopic: other\n\n## Description\n\nEdited.\n",
            )
            .unwrap();
        },
    );
}

#[test]
fn cleanup_apply_worktree_re_verifies_untracked_ticket_under_lock() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home, tasks_wt) = init_toctou_repo(&tmp);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    // Ticketless merged linked worktree + branch.
    let wt3 = wt_base.join("wt-toctou-3");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/toctou-3",
            wt3.to_str().unwrap(),
            "main",
        ],
    );

    // Introduce an untracked ticket file with `Topic: other` while
    // `clean_merged_worktree` holds `merge.lock` waiting on `metadata_lock`.
    assert_worktree_cleanup_re_verifies_ticket_under_lock(
        &repo_dir,
        &home,
        &wt3,
        3,
        "task/toctou-3",
        || {
            fs::write(
                tasks_wt.join("TOCTOU-3 Untracked.md"),
                "# TOCTOU-3: Untracked\n\nStatus: open\nTopic: other\n\n## Description\n\nUntracked.\n",
            )
            .unwrap();
        },
    );
}

#[test]
fn cleanup_apply_branch_keeps_dirty_and_untracked_conflicted_tickets() {
    // End-to-end CLI smoke check for dirty committed and untracked conflicted
    // tickets on branch-only cleanup candidates. Post-preflight and
    // post-prepare under-lock revalidation for Pass 2 is tested
    // deterministically in-process in `src/cli/workflow/cleanup.rs` and via
    // `cleanup_apply_pass2_revalidates_mutable_state_changed_after_batch_scan`.
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home, tasks_wt) = init_toctou_repo(&tmp);

    // Task 1: committed ticket with uncommitted `Topic: other` edit.
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Branch candidate", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");
    run_git(&repo_dir, &["branch", "task/toctou-1", "main"]);
    fs::write(
        tasks_wt.join("TOCTOU-1 Branch candidate.md"),
        "# TOCTOU-1: Branch candidate\n\nStatus: open\nTopic: other\n\n## Description\n\nEdited.\n",
    )
    .unwrap();

    let (code, stdout, stderr) = invoke_cli(&repo_dir, &home, &["cleanup", "1", "--apply"]);
    assert_eq!(code, 0, "cleanup 1 --apply failed:\nstderr:\n{stderr}");
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        stdout.contains("Keep branch task/toctou-1: ") && stdout.contains("uncommitted changes"),
        "expected branch to be kept for uncommitted changes, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("Removed "),
        "branch must not be removed when ticket is dirty:\n{stdout}"
    );
    assert!(
        branch_exists(&repo_dir, &home, "refs/heads/task/toctou-1"),
        "task/toctou-1 must be preserved"
    );

    // Task 2: previously ticketless branch with an untracked conflicted ticket.
    run_git(&repo_dir, &["branch", "task/toctou-2", "main"]);
    fs::write(
        tasks_wt.join("TOCTOU-2 Untracked.md"),
        "# TOCTOU-2: Untracked\n\n<<<<<<< HEAD\nTopic: main\n=======\nTopic: other\n>>>>>>> branch\n",
    )
    .unwrap();

    let (code, stdout, stderr) = invoke_cli(&repo_dir, &home, &["cleanup", "2", "--apply"]);
    assert_eq!(code, 0, "cleanup 2 --apply failed:\nstderr:\n{stderr}");
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        stdout.contains("Keep branch task/toctou-2: ") && stdout.contains("uncommitted changes"),
        "expected branch to be kept for untracked conflicted ticket, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("Removed "),
        "branch must not be removed when untracked conflicted ticket exists:\n{stdout}"
    );
    assert!(
        branch_exists(&repo_dir, &home, "refs/heads/task/toctou-2"),
        "task/toctou-2 must be preserved"
    );
}

#[test]
fn cleanup_apply_pass2_batches_mixed_clean_dirty_busy_and_protected_branches() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "BAT", Some("main"), true);
    let tasks_wt = repo_dir.join("tasks");

    // Create a diverged branch `other` for TOCTOU retargeting.
    run_git(&repo_dir, &["checkout", "-b", "other", "main"]);
    fs::write(repo_dir.join("other.txt"), "diverged\n").unwrap();
    run_git(&repo_dir, &["add", "other.txt"]);
    run_git(&repo_dir, &["commit", "-m", "other commit"]);
    run_git(&repo_dir, &["checkout", "main"]);

    // Task 9: squash-merged (non-ancestor) branch whose tree is integrated into main.
    run_git(&repo_dir, &["checkout", "-b", "task/bat-9", "main"]);
    fs::write(repo_dir.join("squash.txt"), "squashed\n").unwrap();
    run_git(&repo_dir, &["add", "squash.txt"]);
    run_git(&repo_dir, &["commit", "-m", "task 9 work"]);
    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(repo_dir.join("squash.txt"), "squashed\n").unwrap();
    run_git(&repo_dir, &["add", "squash.txt"]);
    run_git(&repo_dir, &["commit", "-m", "squash task 9 into main"]);

    // Task 8: genuinely unmerged branch.
    run_git(&repo_dir, &["checkout", "-b", "task/bat-8", "main"]);
    fs::write(repo_dir.join("unmerged.txt"), "wip\n").unwrap();
    run_git(&repo_dir, &["add", "unmerged.txt"]);
    run_git(&repo_dir, &["commit", "-m", "unmerged work"]);
    run_git(&repo_dir, &["checkout", "main"]);

    // Merged ancestor branches:
    // - task/bat-1 + task/bat-1-99999 (two branches sharing task 1 -> single task_lock)
    // - task/bat-2 (clean at preflight, dirtied mid-flight while blocked on metadata_lock)
    // - task/bat-3 (busy task_lock held)
    // - task/bat-4 (pre-existing dirty ticket)
    // - task/bat-5 (protected by committed Topic: on BAT-20)
    // - task/bat-6 (protected by uncommitted working-tree Topic: on BAT-21)
    // - task/bat-7 (ticketless merged branch)
    // - task/bat-10 (clean merged branch with archived ticket, checks ref-name sort order)
    for branch in [
        "task/bat-1",
        "task/bat-1-99999",
        "task/bat-2",
        "task/bat-3",
        "task/bat-4",
        "task/bat-5",
        "task/bat-6",
        "task/bat-7",
        "task/bat-10",
    ] {
        run_git(&repo_dir, &["branch", branch, "main"]);
    }

    // Seed tickets on `refs/heads/tasks`.
    fs::create_dir_all(tasks_wt.join("archive/0")).unwrap();
    for (rel, body) in [
        ("BAT-1 Clean one.md", "# BAT-1: Clean one\n\nStatus: done\n"),
        (
            "BAT-2 Mid-flight dirty.md",
            "# BAT-2: Mid-flight dirty\n\nStatus: done\n",
        ),
        ("BAT-3 Busy task.md", "# BAT-3: Busy task\n\nStatus: done\n"),
        (
            "BAT-4 Already dirty.md",
            "# BAT-4: Already dirty\n\nStatus: open\n",
        ),
        (
            "BAT-5 Committed protected.md",
            "# BAT-5: Committed protected\n\nStatus: done\n",
        ),
        (
            "BAT-6 Working protected.md",
            "# BAT-6: Working protected\n\nStatus: done\n",
        ),
        ("BAT-8 Unmerged.md", "# BAT-8: Unmerged\n\nStatus: open\n"),
        ("BAT-9 Squashed.md", "# BAT-9: Squashed\n\nStatus: done\n"),
        (
            "archive/0/BAT-10 Archived clean.md",
            "# BAT-10: Archived clean\n\nStatus: done\n",
        ),
        (
            "BAT-20 Targets bat-5.md",
            "# BAT-20: Targets bat-5\n\nStatus: open\nTopic: task/bat-5\n",
        ),
    ] {
        fs::write(tasks_wt.join(rel), body).unwrap();
    }
    run_git(&tasks_wt, &["add", "."]);
    run_git(&tasks_wt, &["commit", "-m", "seed batch tickets"]);

    // Pre-existing dirty ticket on BAT-4 and uncommitted Topic: protecting task/bat-6.
    fs::write(
        tasks_wt.join("BAT-4 Already dirty.md"),
        "# BAT-4: Already dirty\n\nStatus: open\nTopic: other\n",
    )
    .unwrap();
    fs::write(
        tasks_wt.join("BAT-21 Working topic.md"),
        "# BAT-21: Working topic\n\nStatus: open\nTopic: task/bat-6\n",
    )
    .unwrap();

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let meta_lock_path = metadata_lock_path(&opened.common_dir);
    let _busy_lock_3 = StateLock::try_exclusive(&task_lock_path(&state_dir, "BAT", 3)).unwrap();

    // Preview first (batched destination pre-read + single audit).
    let (code, prev, prev_err) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0, "preview err:\n{prev_err}");
    let prev_lines: Vec<&str> = prev.lines().collect();
    assert_eq!(prev_lines.len(), 11, "unexpected preview output:\n{prev}");
    assert_eq!(prev_lines[0], "Would remove branch task/bat-1");
    assert_eq!(prev_lines[1], "Would remove branch task/bat-1-99999");
    assert_eq!(prev_lines[2], "Would remove branch task/bat-10");
    assert_eq!(prev_lines[3], "Would remove branch task/bat-2");
    assert_eq!(prev_lines[4], "Keep branch task/bat-3: task is running");
    assert!(
        prev_lines[5].starts_with("Keep branch task/bat-4: ")
            && prev_lines[5].contains("uncommitted changes"),
        "got: {}",
        prev_lines[5]
    );
    assert_eq!(
        prev_lines[6],
        "Keep branch task/bat-5: branch is the recorded destination for BAT-20; retarget that task first"
    );
    assert_eq!(
        prev_lines[7],
        "Keep branch task/bat-6: branch is the recorded destination for BAT-21; retarget that task first"
    );
    assert_eq!(prev_lines[8], "Would remove branch task/bat-7");
    assert_eq!(
        prev_lines[9],
        "Keep branch task/bat-8: branch is not merged into local main"
    );
    assert_eq!(prev_lines[10], "Would remove branch task/bat-9");

    // Hold metadata_lock during `--apply` so we can verify batch task-lock acquisition
    // and inject a TOCTOU dirty edit on BAT-2 before Pass 2 re-verifies under lock.
    let held_meta = StateLock::try_exclusive(&meta_lock_path).unwrap();
    let mut child = ChildGuard::new(
        tasks_cmd(&repo_dir, &home)
            .args(["cleanup", "--apply"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tasks cleanup --apply"),
    );

    let lock_1 = task_lock_path(&state_dir, "BAT", 1);
    wait_until(
        Duration::from_secs(15),
        "Pass 2 holding only task 1 lock while blocked on metadata_lock",
        || {
            if let Some(status) = child.try_wait().expect("try_wait cleanup --apply") {
                panic!("cleanup --apply exited early ({status}) while metadata_lock was held");
            }
            probe_lock_held(&lock_1).unwrap_or(false)
        },
    );
    // Bounded live task locks: only the active task (BAT-1) may hold its task
    // lock while blocked on metadata_lock; other eligible tasks and preflight-
    // rejected tasks (dirty BAT-4, unmerged BAT-8) must not hold locks.
    for other in [2, 4, 5, 6, 7, 8, 9, 10] {
        let lock_other = task_lock_path(&state_dir, "BAT", other);
        assert!(
            !probe_lock_held(&lock_other).unwrap(),
            "task lock for BAT-{other} must not be held while Pass 2 is blocked on BAT-1"
        );
    }

    // Dirty BAT-2 mid-flight before releasing metadata_lock.
    fs::write(
        tasks_wt.join("BAT-2 Mid-flight dirty.md"),
        "# BAT-2: Mid-flight dirty\n\nStatus: done\nTopic: other\n",
    )
    .unwrap();
    drop(held_meta);

    let out = child.wait_with_output().expect("wait for cleanup --apply");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "cleanup --apply failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");

    let apply_lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(apply_lines.len(), 11, "unexpected apply output:\n{stdout}");
    assert_eq!(apply_lines[0], "Removed branch task/bat-1");
    assert_eq!(apply_lines[1], "Removed branch task/bat-1-99999");
    assert_eq!(apply_lines[2], "Removed branch task/bat-10");
    assert!(
        apply_lines[3].starts_with("Keep branch task/bat-2: ")
            && apply_lines[3].contains("uncommitted changes"),
        "expected TOCTOU dirty rejection for bat-2, got: {}",
        apply_lines[3]
    );
    assert!(
        apply_lines[4].starts_with("Keep branch task/bat-3: ")
            && apply_lines[4].contains("already has a running agent or task operation"),
        "expected busy rejection for bat-3, got: {}",
        apply_lines[4]
    );
    assert!(
        apply_lines[5].starts_with("Keep branch task/bat-4: ")
            && apply_lines[5].contains("uncommitted changes"),
        "got: {}",
        apply_lines[5]
    );
    assert_eq!(
        apply_lines[6],
        "Keep branch task/bat-5: branch is the recorded destination for BAT-20; retarget that task first"
    );
    assert_eq!(
        apply_lines[7],
        "Keep branch task/bat-6: branch is the recorded destination for BAT-21; retarget that task first"
    );
    assert_eq!(apply_lines[8], "Removed branch task/bat-7");
    assert_eq!(
        apply_lines[9],
        "Keep branch task/bat-8: branch is not merged into local main"
    );
    assert_eq!(apply_lines[10], "Removed branch task/bat-9");

    // Verify final Git branch state.
    for removed in [
        "refs/heads/task/bat-1",
        "refs/heads/task/bat-1-99999",
        "refs/heads/task/bat-7",
        "refs/heads/task/bat-9",
        "refs/heads/task/bat-10",
    ] {
        assert!(
            !branch_exists(&repo_dir, &home, removed),
            "{removed} should have been removed"
        );
    }
    for kept in [
        "refs/heads/task/bat-2",
        "refs/heads/task/bat-3",
        "refs/heads/task/bat-4",
        "refs/heads/task/bat-5",
        "refs/heads/task/bat-6",
        "refs/heads/task/bat-8",
    ] {
        assert!(
            branch_exists(&repo_dir, &home, kept),
            "{kept} should have been preserved"
        );
    }
}

#[test]
fn cleanup_apply_pass2_revalidates_mutable_state_changed_after_batch_scan() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "MID", Some("main"), true);
    let tasks_wt = repo_dir.join("tasks");
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    // Create a detached linked worktree so mid-pass rebase and bisect
    // reservations can be injected after the Pass 2 batch scan completes.
    let wt_det = wt_base.join("wt-mid-det");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "--detach",
            wt_det.to_str().unwrap(),
            "main",
        ],
    );
    let det_gitdir = repo_dir.join(".git/worktrees/wt-mid-det");

    for n in 1..=8 {
        run_git(&repo_dir, &["branch", &format!("task/mid-{n}"), "main"]);
    }
    for (rel, body) in [
        ("MID-1 First.md", "# MID-1: First\n\nStatus: done\n"),
        ("MID-2 Checkout.md", "# MID-2: Checkout\n\nStatus: done\n"),
        ("MID-3 Rebase.md", "# MID-3: Rebase\n\nStatus: done\n"),
        ("MID-4 Bisect.md", "# MID-4: Bisect\n\nStatus: done\n"),
        ("MID-5 Dirty.md", "# MID-5: Dirty\n\nStatus: done\n"),
        // MID-6 intentionally absent (ticketless during preflight).
        ("MID-7 Topic.md", "# MID-7: Topic\n\nStatus: done\n"),
        ("MID-8 Clean.md", "# MID-8: Clean\n\nStatus: done\n"),
    ] {
        fs::write(tasks_wt.join(rel), body).unwrap();
    }
    run_git(&tasks_wt, &["add", "."]);
    run_git(&tasks_wt, &["commit", "-m", "seed mid-pass tickets"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // Once `task/mid-1` finishes and emits its output line, Pass 2's shared
    // preflight batch scan has already completed across all 8 branches. Mutate
    // non-ref state for tasks 2..=7 without changing any pinned ref OID.
    let mut out = TriggerWriter::new("Removed branch task/mid-1\n", || {
        fs::write(repo_dir.join(".git/HEAD"), "ref: refs/heads/task/mid-2\n").unwrap();
        fs::create_dir_all(det_gitdir.join("rebase-merge")).unwrap();
        fs::write(
            det_gitdir.join("rebase-merge/head-name"),
            "refs/heads/task/mid-3\n",
        )
        .unwrap();
        fs::write(det_gitdir.join("BISECT_START"), "refs/heads/task/mid-4\n").unwrap();
        fs::write(
            tasks_wt.join("MID-5 Dirty.md"),
            "# MID-5: Dirty\n\nStatus: done\nTopic: other\n",
        )
        .unwrap();
        fs::write(
            tasks_wt.join("MID-6 Untracked.md"),
            "# MID-6: Untracked\n\nStatus: open\nTopic: other\n",
        )
        .unwrap();
        fs::write(
            tasks_wt.join("MID-99 Working topic.md"),
            "# MID-99: Working topic\n\nStatus: open\nTopic: task/mid-7\n",
        )
        .unwrap();
    });

    apply_cleanup(
        &repo_dir,
        &opened,
        &env,
        "MID",
        "task/",
        None,
        &test_sig_env(),
        &mut out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    assert!(
        out.fired(),
        "expected TriggerWriter to fire after task/mid-1 removal"
    );

    let text = out.into_string();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 8, "unexpected output:\n{text}");
    assert_eq!(lines[0], "Removed branch task/mid-1");
    assert!(
        lines[1].starts_with("Keep branch task/mid-2: still checked out at "),
        "got: {}",
        lines[1]
    );
    assert!(
        lines[2].starts_with("Keep branch task/mid-3: rebase at ")
            && lines[2].contains("still uses the branch"),
        "got: {}",
        lines[2]
    );
    assert!(
        lines[3].starts_with("Keep branch task/mid-4: bisect at ")
            && lines[3].contains("still uses the branch"),
        "got: {}",
        lines[3]
    );
    assert!(
        lines[4].starts_with("Keep branch task/mid-5: ")
            && lines[4].contains("uncommitted changes"),
        "got: {}",
        lines[4]
    );
    assert!(
        lines[5].starts_with("Keep branch task/mid-6: ")
            && lines[5].contains("uncommitted changes"),
        "got: {}",
        lines[5]
    );
    assert_eq!(
        lines[6],
        "Keep branch task/mid-7: branch is the recorded destination for MID-99; retarget that task first"
    );
    assert_eq!(lines[7], "Removed branch task/mid-8");

    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/mid-1"));
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/mid-8"));
    for n in 2..=7 {
        assert!(
            branch_exists(&repo_dir, &home, &format!("refs/heads/task/mid-{n}")),
            "task/mid-{n} must be preserved after mid-pass mutation"
        );
    }
}

#[test]
fn cleanup_pass1_preserves_untracked_state_and_honors_ignored_policy_under_show_untracked_files_no()
{
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "UNT", Some("main"), true);
    let tasks_wt = repo_dir.join("tasks");

    fs::write(repo_dir.join(".gitignore"), "*.ign\n").unwrap();
    run_git(&repo_dir, &["add", ".gitignore"]);
    run_git(&repo_dir, &["commit", "-m", "ignore *.ign"]);
    run_git(&repo_dir, &["config", "status.showUntrackedFiles", "no"]);

    // Task 1: committed ticket, merged worktree with an ordinary untracked file.
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", "Untracked wt", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let wt1 = tmp.path().join("wt-unt-1");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/unt-1",
            wt1.to_str().unwrap(),
            "main",
        ],
    );
    let precious = wt1.join("keep-me.txt");
    fs::write(&precious, "precious untracked\n").unwrap();

    // Task 2: committed ticket, merged worktree with only an ignored file (discarded by Pass 1).
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", "Ignored wt", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let wt2 = tmp.path().join("wt-unt-2");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/unt-2",
            wt2.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(wt2.join("build.ign"), "ignored artifact\n").unwrap();

    // Task 3: clean merged worktree whose ticket in tasks/ is untracked.
    let wt3 = tmp.path().join("wt-unt-3");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/unt-3",
            wt3.to_str().unwrap(),
            "main",
        ],
    );
    let untracked_t3 = tasks_wt.join("UNT-3 Untracked ticket.md");
    let t3_body = "# UNT-3: Untracked ticket\n\nStatus: open\n\n## Description\n\nLocal.\n";
    fs::write(&untracked_t3, t3_body).unwrap();

    // Task 4: clean merged worktree whose branch is protected by an untracked ticket's Topic:.
    let wt4 = tmp.path().join("wt-unt-4");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/unt-4",
            wt4.to_str().unwrap(),
            "main",
        ],
    );
    let protector = tasks_wt.join("UNT-90 Protector.md");
    let protector_body =
        "# UNT-90: Protector\n\nStatus: open\nTopic: task/unt-4\n\n## Description\n\nProtect.\n";
    fs::write(&protector, protector_body).unwrap();

    let tasks_head_before = run_git(&repo_dir, &["rev-parse", "refs/heads/tasks"]);
    let b1_before = run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-1"]);
    let b3_before = run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-3"]);
    let b4_before = run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-4"]);

    // Preview must reflect all refusals and the eligible ignored-only removal.
    let (code, preview, stderr) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0, "preview failed:\n{stderr}");
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        preview.contains("Keep ") && preview.contains("keep-me.txt"),
        "preview must report untracked keep-me.txt refusal:\n{preview}"
    );
    assert!(
        preview.contains("Would remove ") && preview.contains("wt-unt-2"),
        "preview must still allow ignored-only checkout removal:\n{preview}"
    );
    assert!(
        preview.contains("uncommitted changes") && preview.contains("wt-unt-3"),
        "preview must refuse worktree with untracked ticket:\n{preview}"
    );
    assert!(
        preview.contains("recorded destination for UNT-90") && preview.contains("wt-unt-4"),
        "preview must refuse worktree protected by untracked Topic:\n{preview}"
    );

    // Apply must preserve tasks 1, 3, and 4 (and all task/ref state) while removing task 2.
    let (code, applied, stderr) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "apply failed:\n{stderr}");
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        applied.contains("keep-me.txt")
            && applied.contains("uncommitted changes")
            && applied.contains("recorded destination for UNT-90"),
        "apply must keep protected checkouts:\n{applied}"
    );
    assert!(
        applied.contains("Removed ") && applied.contains("branch task/unt-2"),
        "apply must still remove ignored-only checkout and branch:\n{applied}"
    );

    assert!(wt1.exists(), "wt-unt-1 must be preserved");
    assert_eq!(
        fs::read_to_string(&precious).unwrap(),
        "precious untracked\n"
    );
    assert!(!wt2.exists(), "ignored-only wt-unt-2 should be removed");
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/unt-2"));
    assert!(wt3.exists(), "wt-unt-3 must be preserved");
    assert!(wt4.exists(), "wt-unt-4 must be preserved");
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-1"]),
        b1_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-3"]),
        b3_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-4"]),
        b4_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/tasks"]),
        tasks_head_before,
        "refs/heads/tasks must remain unchanged"
    );
    assert_eq!(fs::read_to_string(&untracked_t3).unwrap(), t3_body);
    assert_eq!(fs::read_to_string(&protector).unwrap(), protector_body);
}

#[test]
fn cleanup_pass2_respects_untracked_ticket_state_and_destination_protection_under_show_untracked_files_no()
 {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "UNT", Some("main"), true);
    let tasks_wt = repo_dir.join("tasks");

    run_git(&repo_dir, &["config", "status.showUntrackedFiles", "no"]);

    for branch in ["task/unt-1", "task/unt-2", "task/unt-3", "task/unt-4"] {
        run_git(&repo_dir, &["branch", branch, "main"]);
    }

    // 1. Untracked ticket for previously ticketless branch task/unt-1.
    let untracked_t1 = tasks_wt.join("UNT-1 Untracked.md");
    let t1_body = "# UNT-1: Untracked\n\nStatus: open\n\n## Description\n\nUntracked.\n";
    fs::write(&untracked_t1, t1_body).unwrap();

    // 2. Destination protection via untracked root ticket for task/unt-2.
    let root_protector = tasks_wt.join("UNT-90 Root protector.md");
    let root_body = "# UNT-90: Root protector\n\nStatus: open\nTopic: task/unt-2\n\n## Description\n\nProtect.\n";
    fs::write(&root_protector, root_body).unwrap();

    // 3. Destination protection via untracked archived ticket for task/unt-3.
    let archive_bucket = tasks_wt.join("archive/0");
    fs::create_dir_all(&archive_bucket).unwrap();
    let arch_protector = archive_bucket.join("UNT-91 Archived protector.md");
    let arch_body = "# UNT-91: Archived protector\n\nStatus: done\nTopic: task/unt-3\n\n## Description\n\nProtect.\n";
    fs::write(&arch_protector, arch_body).unwrap();

    let tasks_head_before = run_git(&repo_dir, &["rev-parse", "refs/heads/tasks"]);
    let b1_before = run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-1"]);
    let b2_before = run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-2"]);
    let b3_before = run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-3"]);

    // Preview must keep tasks 1..=3 and offer to remove clean task/unt-4.
    let (code, preview, stderr) = invoke_cli(&repo_dir, &home, &["cleanup"]);
    assert_eq!(code, 0, "preview failed:\n{stderr}");
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        preview.contains("Keep branch task/unt-1: ") && preview.contains("uncommitted changes"),
        "preview must refuse branch with untracked ticket:\n{preview}"
    );
    assert!(
        preview.contains(
            "Keep branch task/unt-2: branch is the recorded destination for UNT-90; retarget that task first"
        ),
        "preview must respect untracked root Topic:\n{preview}"
    );
    assert!(
        preview.contains(
            "Keep branch task/unt-3: branch is the recorded destination for UNT-91; retarget that task first"
        ),
        "preview must respect untracked archived Topic:\n{preview}"
    );
    assert!(
        preview.contains("Would remove branch task/unt-4"),
        "preview must still offer clean task/unt-4:\n{preview}"
    );

    // Apply must keep tasks 1..=3 and task metadata unchanged while deleting task/unt-4.
    let (code, applied, stderr) = invoke_cli(&repo_dir, &home, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "apply failed:\n{stderr}");
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        applied.contains("Keep branch task/unt-1: ") && applied.contains("uncommitted changes"),
        "apply must refuse branch with untracked ticket:\n{applied}"
    );
    assert!(
        applied.contains(
            "Keep branch task/unt-2: branch is the recorded destination for UNT-90; retarget that task first"
        ),
        "apply must respect untracked root Topic:\n{applied}"
    );
    assert!(
        applied.contains(
            "Keep branch task/unt-3: branch is the recorded destination for UNT-91; retarget that task first"
        ),
        "apply must respect untracked archived Topic:\n{applied}"
    );
    assert!(
        applied.contains("Removed branch task/unt-4"),
        "apply must remove clean task/unt-4:\n{applied}"
    );

    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-1"]),
        b1_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-2"]),
        b2_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/unt-3"]),
        b3_before
    );
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/unt-4"));
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/tasks"]),
        tasks_head_before,
        "refs/heads/tasks must remain unchanged"
    );
    assert_eq!(fs::read_to_string(&untracked_t1).unwrap(), t1_body);
    assert_eq!(fs::read_to_string(&root_protector).unwrap(), root_body);
    assert_eq!(fs::read_to_string(&arch_protector).unwrap(), arch_body);
}

#[test]
fn cleanup_apply_pass1_revalidates_non_ancestor_policy_change_with_unchanged_oids() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "POL1", Some("main"), true);
    let wt_base = fs::canonicalize(tmp.path()).unwrap();

    // Create a squashed non-ancestor task branch and linked worktree.
    run_git(&repo_dir, &["checkout", "-b", "task/pol1-1", "main"]);
    fs::write(repo_dir.join("README.md"), "squashed content\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "task work"]);

    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(repo_dir.join("README.md"), "squashed content\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "squash task work"]);

    let wt1 = wt_base.join("wt-pol1-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt1.to_str().unwrap(), "task/pol1-1"],
    );

    let branch_oid_before = run_git(&repo_dir, &["rev-parse", "refs/heads/task/pol1-1"]);
    let main_oid_before = run_git(&repo_dir, &["rev-parse", "refs/heads/main"]);
    let tasks_oid_before = run_git(&repo_dir, &["rev-parse", "refs/heads/tasks"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let merge_lock_path = state_dir.join("merge.lock");
    let meta_lock_path = metadata_lock_path(&opened.common_dir);

    // Hold `metadata_lock` so `tasks cleanup 1 --apply` completes preflight merge
    // simulation and acquires `merge.lock`, then blocks before locking refs.
    let held_meta = StateLock::try_exclusive(&meta_lock_path).unwrap();
    let mut child = ChildGuard::new(
        tasks_cmd(&repo_dir, &home)
            .args(["cleanup", "1", "--apply"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tasks cleanup 1 --apply"),
    );
    wait_until(
        Duration::from_secs(15),
        "cleanup 1 holding merge.lock while blocked on metadata_lock",
        || {
            if let Some(status) = child
                .try_wait()
                .expect("try_wait tasks cleanup while waiting for merge.lock")
            {
                panic!("cleanup 1 exited early ({status}) before acquiring merge.lock");
            }
            probe_lock_held(&merge_lock_path).unwrap_or(false)
        },
    );

    // Introduce an uncommitted merge attribute policy in the destination checkout
    // without touching any ref OID.
    fs::write(repo_dir.join(".gitattributes"), "README.md merge=custom\n").unwrap();
    assert!(probe_lock_held(&merge_lock_path).unwrap());
    drop(held_meta);

    let out = child
        .wait_with_output()
        .expect("wait for tasks cleanup 1 --apply");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "cleanup 1 --apply failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stderr.is_empty(), "unexpected stderr:\n{stderr}");
    assert!(
        stdout.contains(&format!(
            "Keep {}: unsupported cleanup merge attribute at 'README.md'",
            wt1.display()
        )),
        "expected Pass 1 to reject after policy change, got:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "Keep branch task/pol1-1: unsupported cleanup merge attribute at 'README.md'"
        ),
        "expected Pass 2 to reject after policy change, got:\n{stdout}"
    );
    assert!(
        !stdout.contains("Removed "),
        "neither worktree nor branch may be removed:\n{stdout}"
    );
    assert!(wt1.exists(), "worktree must be preserved");
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/pol1-1"]),
        branch_oid_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/main"]),
        main_oid_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/tasks"]),
        tasks_oid_before
    );
}

#[test]
fn cleanup_apply_pass2_revalidates_non_ancestor_policy_change_after_preflight() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo_with(&tmp, "POL2", Some("main"), true);
    let tasks_wt = repo_dir.join("tasks");

    run_git(&repo_dir, &["branch", "topic", "main"]);

    // Squashed non-ancestor commit on `main`.
    run_git(&repo_dir, &["checkout", "-b", "squash-main", "main"]);
    fs::write(repo_dir.join("README.md"), "main v2\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "squash-main"]);

    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(repo_dir.join("README.md"), "main v2\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "main v2"]);

    // Squashed non-ancestor commit on unchecked-out `topic`.
    run_git(&repo_dir, &["checkout", "-b", "squash-topic", "topic"]);
    fs::write(repo_dir.join("README.md"), "topic v2\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "squash-topic"]);

    run_git(&repo_dir, &["checkout", "topic"]);
    fs::write(repo_dir.join("README.md"), "topic v2\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "topic v2"]);
    run_git(&repo_dir, &["checkout", "main"]);

    run_git(&repo_dir, &["branch", "task/pol2-1", "main"]);
    run_git(&repo_dir, &["branch", "task/pol2-2", "squash-main"]);
    run_git(&repo_dir, &["branch", "task/pol2-3", "squash-topic"]);
    run_git(&repo_dir, &["branch", "task/pol2-4", "main"]);

    for (rel, body) in [
        ("POL2-1 Trigger.md", "# POL2-1: Trigger\n\nStatus: done\n"),
        ("POL2-2 MainAttr.md", "# POL2-2: MainAttr\n\nStatus: done\n"),
        (
            "POL2-3 TopicCfg.md",
            "# POL2-3: TopicCfg\n\nStatus: done\nTopic: topic\n",
        ),
        ("POL2-4 Ancestor.md", "# POL2-4: Ancestor\n\nStatus: done\n"),
    ] {
        fs::write(tasks_wt.join(rel), body).unwrap();
    }
    run_git(&tasks_wt, &["add", "."]);
    run_git(&tasks_wt, &["commit", "-m", "seed pol2 tickets"]);

    let b2_before = run_git(&repo_dir, &["rev-parse", "refs/heads/task/pol2-2"]);
    let b3_before = run_git(&repo_dir, &["rev-parse", "refs/heads/task/pol2-3"]);
    let main_before = run_git(&repo_dir, &["rev-parse", "refs/heads/main"]);
    let topic_before = run_git(&repo_dir, &["rev-parse", "refs/heads/topic"]);
    let tasks_before = run_git(&repo_dir, &["rev-parse", "refs/heads/tasks"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // Once `task/pol2-1` is removed, Pass 2's speculative preflight has already
    // classified all 4 branches as eligible. Change merge policies without
    // modifying any pinned ref OID.
    let mut out = TriggerWriter::new("Removed branch task/pol2-1\n", || {
        fs::write(repo_dir.join(".gitattributes"), "README.md merge=custom\n").unwrap();
        run_git(
            &repo_dir,
            &["config", "branch.topic.mergeoptions", "--no-ff"],
        );
    });

    apply_cleanup(
        &repo_dir,
        &opened,
        &env,
        "POL2",
        "task/",
        None,
        &test_sig_env(),
        &mut out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    assert!(
        out.fired(),
        "expected TriggerWriter to fire after task/pol2-1 removal"
    );

    let text = out.into_string();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "unexpected output:\n{text}");
    assert_eq!(lines[0], "Removed branch task/pol2-1");
    assert_eq!(
        lines[1],
        "Keep branch task/pol2-2: unsupported cleanup merge attribute at 'README.md'"
    );
    assert_eq!(
        lines[2],
        "Keep branch task/pol2-3: unsupported cleanup merge policy: branch.topic.mergeoptions"
    );
    // Ancestor branch still uses the ancestry shortcut despite `.gitattributes`.
    assert_eq!(lines[3], "Removed branch task/pol2-4");

    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/pol2-1"));
    assert!(!branch_exists(&repo_dir, &home, "refs/heads/task/pol2-4"));
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/pol2-2"]),
        b2_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/task/pol2-3"]),
        b3_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/main"]),
        main_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/topic"]),
        topic_before
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "refs/heads/tasks"]),
        tasks_before
    );
}

#[test]
fn cleanup_formats_relative_and_home_abbreviated_paths_and_lock_contention() {
    let tmp = TempDir::new().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let fake_home = base.join("home");
    let repo_dir = fake_home.join("code/project");
    fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
    run_git(&repo_dir, &["add", "f.txt"]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    let env = clean_env(&fake_home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, "PRJ", Some("main"), &test_sig_env(), true).unwrap();

    // 1. Worktree under .agent-worktrees/ with a held task lock and saved claim.
    let wt1 = repo_dir.join(".agent-worktrees/prj-1-123");
    fs::create_dir_all(wt1.parent().unwrap()).unwrap();
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/prj-1-123",
            wt1.to_str().unwrap(),
            "main",
        ],
    );
    // 2. Single-component worktree directly under cwd (dirty so kept).
    let wt2 = repo_dir.join("wt-single");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/prj-2",
            wt2.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(wt2.join("dirty.txt"), "dirty\n").unwrap();
    // 3. Worktree outside cwd, inside $HOME (dirty so kept).
    let wt3 = fake_home.join("external-wt-3");
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "task/prj-3",
            wt3.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(wt3.join("dirty.txt"), "dirty\n").unwrap();

    let state_dir = repo_state_dir(&opened.common_dir);
    fs::create_dir_all(&state_dir).unwrap();
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: wt1.to_string_lossy().into_owned(),
            branch: "refs/heads/task/prj-1-123".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    let _held = StateLock::try_exclusive(&task_lock_path(&state_dir, "PRJ", 1)).unwrap();

    let (code, apply_out, err) = invoke_cli(&repo_dir, &fake_home, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "cleanup --apply failed: {err}");
    assert!(
        apply_out.contains(
            "Keep .agent-worktrees/prj-1-123: PRJ-1 already has a running agent or task operation: .agent-worktrees/prj-1-123\n"
        ),
        "expected relative worktree + relative lock contention path, got:\n{apply_out}"
    );
    assert!(
        apply_out.contains(
            "Keep branch task/prj-1-123: PRJ-1 already has a running agent or task operation: .agent-worktrees/prj-1-123\n"
        ),
        "expected relative lock contention path on branch line, got:\n{apply_out}"
    );
    assert!(
        apply_out.contains("Keep ./wt-single: worktree is dirty:"),
        "expected ./ prefix for single-component worktree, got:\n{apply_out}"
    );
    assert!(
        apply_out.contains("Keep branch task/prj-2: still checked out at ./wt-single\n"),
        "expected ./ prefix in checked-out reservation, got:\n{apply_out}"
    );
    assert!(
        apply_out.contains("Keep ~/external-wt-3: worktree is dirty:"),
        "expected ~/ abbreviation for worktree outside cwd, got:\n{apply_out}"
    );
    assert!(
        apply_out.contains("Keep branch task/prj-3: still checked out at ~/external-wt-3\n"),
        "expected ~/ abbreviation in checked-out reservation, got:\n{apply_out}"
    );

    // Invoking from a subdirectory falls back to ~/ for worktrees outside cwd.
    let sub = repo_dir.join("sub");
    fs::create_dir(&sub).unwrap();
    let (code, sub_out, err) = invoke_cli(&sub, &fake_home, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "subdir cleanup --apply failed: {err}");
    assert!(
        sub_out.contains(
            "Keep ~/code/project/.agent-worktrees/prj-1-123: PRJ-1 already has a running agent or task operation: ~/code/project/.agent-worktrees/prj-1-123\n"
        ),
        "expected ~/ fallback from subdirectory, got:\n{sub_out}"
    );
    assert!(
        sub_out.contains("Keep branch task/prj-2: still checked out at ~/code/project/wt-single\n"),
        "expected ~/ fallback for single-component worktree from subdir, got:\n{sub_out}"
    );
}
