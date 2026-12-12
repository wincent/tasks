use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::fixtures::{
    TriggerWriter, add_task_worktree, clean_env, init_tasks_repo, invoke_cli as invoke, run_git,
    test_sig_env, wait_until,
};
use tasks::cli::workflow::{checkout_use_lock_path, merge_task_with_presentation_and_cwd};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::{ExpectedWorktreePaths, read_head, reference_exact, remove_worktree_with_cwd};
use tasks::state::{StateLock, probe_lock_held, repo_state_dir};
use tasks::store::TaskStore;
use tasks::terminal::Presentation;
use tasks::transactions::RefTransaction;
use tempfile::TempDir;

fn setup_committed_task_worktree(
    repo: &Path,
    home: &Path,
    tmp: &TempDir,
    title: &str,
    wt_name: &str,
    file: &str,
    content: &str,
) -> PathBuf {
    let (code, _, err) = invoke(repo, home, &["create", title, "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let wt = add_task_worktree(repo, tmp, wt_name, "task/mrg-1", "main");
    fs::write(wt.join(file), content).unwrap();
    run_git(&wt, &["add", file]);
    run_git(&wt, &["commit", "-m", file]);
    wt
}

/// Runs `merge_task_with_presentation_and_cwd` with `mutate` invoked right
/// after `commit_status_for_topic` and immediately before
/// `auto_remove_merged_checkout`, asserting that auto-removal fails closed and
/// preserves the task worktree.
fn assert_auto_removal_fails_closed_after_mutation(
    label: &str,
    mutate: impl FnOnce(&Path, &Path, &Path),
    expected_err_substr: &str,
) {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let wt =
        setup_committed_task_worktree(&repo, &home, &tmp, label, "wt-case", "feat.txt", "feat\n");

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    let ticket_path = repo.join("tasks").join(format!("MRG-1 {label}.md"));
    let repo_clone = repo.clone();
    let wt_clone = wt.clone();
    let mut out = TriggerWriter::new("merged into local ", move || {
        mutate(&repo_clone, &ticket_path, &wt_clone);
    });
    let mut err_buf = Vec::new();
    merge_task_with_presentation_and_cwd(
        &opened,
        &env,
        &mut store,
        &repo,
        1,
        None,
        &test_sig_env(),
        &mut out,
        &mut err_buf,
        Presentation::default(),
        Presentation::default(),
    )
    .unwrap_or_else(|e| panic!("[{label}] merge_task failed: {e:?}"));

    let out_str = out.into_string();
    let err_str = String::from_utf8_lossy(&err_buf);
    assert!(
        out_str.contains("merged into local main."),
        "[{label}] out={out_str}"
    );
    assert!(
        err_str.contains(&format!("Kept checkout {}: ", wt.display()))
            && err_str.contains(expected_err_substr),
        "[{label}] expected Kept checkout containing {expected_err_substr:?}, got: {err_str}"
    );
    assert!(
        wt.exists(),
        "[{label}] task worktree must be kept on auto-removal failure"
    );
}

/// Holds a concurrent ref lock on `locked_ref` across
/// `auto_remove_merged_checkout` and asserts `RefTransaction::lock_refs` fails
/// closed while keeping the checkout intact.
fn assert_auto_removal_fails_closed_when_ref_locked(locked_ref: &str) {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let wt = setup_committed_task_worktree(
        &repo,
        &home,
        &tmp,
        "Locked ref",
        "wt-locked-ref",
        "feat.txt",
        "feat\n",
    );

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();

    let mut held_tx: Option<RefTransaction<'_>> = None;
    let mut out = TriggerWriter::new("merged into local ", || {
        let head = reference_exact(&opened, locked_ref).unwrap().id.unwrap();
        let mut expected = BTreeMap::new();
        expected.insert(locked_ref.to_string(), Some(head));
        held_tx = Some(RefTransaction::lock_refs(&opened, &expected).unwrap());
    });
    let mut err_buf = Vec::new();
    merge_task_with_presentation_and_cwd(
        &opened,
        &env,
        &mut store,
        &repo,
        1,
        None,
        &test_sig_env(),
        &mut out,
        &mut err_buf,
        Presentation::default(),
        Presentation::default(),
    )
    .unwrap();

    assert!(
        out.fired(),
        "expected pre-removal hook to acquire {locked_ref} lock"
    );
    drop(out);
    assert!(
        held_tx.is_some(),
        "expected pre-removal hook to acquire {locked_ref} lock"
    );
    let err_str = String::from_utf8_lossy(&err_buf);
    assert!(
        err_str.contains(&format!("Kept checkout {}: ", wt.display()))
            && err_str.contains(locked_ref),
        "expected Kept checkout due to locked {locked_ref}, got: {err_str}"
    );
    assert!(
        wt.exists(),
        "task worktree must be kept when {locked_ref} cannot be pinned"
    );
}

#[test]
fn auto_removal_discards_gitignored_files_in_clean_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join(".gitignore"), "target/\n*.tmp\n").unwrap();
    run_git(&repo, &["add", ".gitignore"]);
    run_git(&repo, &["commit", "-m", "add gitignore"]);

    let wt = setup_committed_task_worktree(
        &repo,
        &home,
        &tmp,
        "Clean ignored",
        "wt-1",
        "feat.txt",
        "ok\n",
    );
    // Create gitignored build artifacts inside the task checkout.
    fs::create_dir_all(wt.join("target/debug")).unwrap();
    fs::write(wt.join("target/debug/out.o"), "obj").unwrap();
    fs::write(wt.join("scratch.tmp"), "tmp").unwrap();

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.contains("merged into local main."), "out={out}");
    assert!(
        !err.contains("Kept checkout"),
        "should auto-remove ignored files: err={err}"
    );
    assert!(
        !wt.exists(),
        "task worktree with only gitignored files must be removed"
    );
}

#[test]
fn auto_removal_keeps_checkout_when_cwd_is_inside_it() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let wt = setup_committed_task_worktree(
        &repo,
        &home,
        &tmp,
        "Cwd inside",
        "wt-cwd",
        "a.txt",
        "hello\n",
    );

    let (code, out, err) = invoke(&wt, &home, &["merge"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.contains("merged into local main."), "out={out}");
    assert!(
        err.contains(&format!("Kept checkout {}: ", wt.display()))
            && err.contains("current directory is inside this checkout"),
        "expected Kept checkout notice, got: {err}"
    );
    assert!(wt.exists(), "worktree must be kept when cwd is inside it");
}

#[test]
fn auto_removal_keeps_checkout_containing_submodule_gitlink() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let sub_src = home.join("sub-src");
    fs::create_dir(&sub_src).unwrap();
    run_git(&sub_src, &["init", "-b", "main"]);
    fs::write(sub_src.join("s.txt"), "sub\n").unwrap();
    run_git(&sub_src, &["add", "s.txt"]);
    run_git(&sub_src, &["commit", "-m", "sub init"]);
    let sub_sha = run_git(&sub_src, &["rev-parse", "HEAD"]).trim().to_owned();

    let (code, _, err) = invoke(&repo, &home, &["create", "With submodule", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let wt = add_task_worktree(&repo, &tmp, "wt-sub", "task/mrg-1", "main");
    // Add a gitlink entry directly to the index + empty subdir so it's clean with a gitlink.
    fs::create_dir(wt.join("submod")).unwrap();
    run_git(
        &wt,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{sub_sha},submod"),
        ],
    );
    run_git(&wt, &["commit", "-m", "add gitlink"]);

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.contains("merged into local main."), "out={out}");
    assert!(
        err.contains(&format!("Kept checkout {}: ", wt.display())) && err.contains("submodule"),
        "expected submodule Kept checkout notice, got: {err}"
    );
    assert!(wt.exists(), "worktree containing submodule must be kept");
}

#[test]
fn auto_removal_keeps_checkout_containing_nested_git_repo_in_ignored_dir() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join(".gitignore"), "ignored-dir/\n").unwrap();
    run_git(&repo, &["add", ".gitignore"]);
    run_git(&repo, &["commit", "-m", "ignore dir"]);

    let wt = setup_committed_task_worktree(
        &repo,
        &home,
        &tmp,
        "Nested git",
        "wt-nested-git",
        "c.txt",
        "c\n",
    );

    let nested_repo = wt.join("ignored-dir/nested");
    fs::create_dir_all(&nested_repo).unwrap();
    run_git(&nested_repo, &["init", "-b", "main"]);

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.contains("merged into local main."), "out={out}");
    assert!(
        err.contains(&format!("Kept checkout {}: ", wt.display()))
            && err.contains("nested Git repository"),
        "expected nested Git repository Kept checkout notice, got: {err}"
    );
    assert!(
        nested_repo.join(".git").exists(),
        "nested git repo must be preserved"
    );
}

#[test]
fn auto_removal_refuses_checkout_containing_nested_registered_worktree() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join(".gitignore"), "inner-wt/\n").unwrap();
    run_git(&repo, &["add", ".gitignore"]);
    run_git(&repo, &["commit", "-m", "ignore inner-wt"]);

    let wt =
        setup_committed_task_worktree(&repo, &home, &tmp, "Nested wt", "wt-outer", "d.txt", "d\n");

    let inner_wt = wt.join("inner-wt");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "other-branch",
            inner_wt.to_str().unwrap(),
            "main",
        ],
    );

    let opened = open_fail_closed(&repo, &clean_env(&home), &OpenHooks::default()).unwrap();
    let wt_open = open_fail_closed(&wt, &clean_env(&home), &OpenHooks::default()).unwrap();
    let head = read_head(&wt_open).unwrap();
    let exp = ExpectedWorktreePaths {
        git_dir: wt_open.git_dir.clone(),
        common_dir: wt_open.common_dir.clone(),
        work_dir: wt.clone(),
    };
    let err = remove_worktree_with_cwd(
        &opened,
        &clean_env(&home),
        "wt-outer",
        &exp,
        &head,
        true,
        Some(&repo),
    )
    .unwrap_err();
    assert!(
        err.contains("another registered worktree"),
        "expected nested registered worktree refusal, got: {err}"
    );
    assert!(inner_wt.exists());
}

#[test]
fn auto_removal_protects_nested_uppercase_dot_git_repo() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join(".gitignore"), "ignored-dir/\n").unwrap();
    run_git(&repo, &["add", ".gitignore"]);
    run_git(&repo, &["commit", "-m", "ignore dir"]);

    let wt = setup_committed_task_worktree(
        &repo,
        &home,
        &tmp,
        "Nested upper git",
        "wt-nested-upper-git",
        "c.txt",
        "c\n",
    );

    let nested_repo = wt.join("ignored-dir/nested");
    fs::create_dir_all(nested_repo.join(".GIT")).unwrap();
    fs::write(nested_repo.join(".GIT/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(nested_repo.join("keep.txt"), "do not delete\n").unwrap();

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "stderr={err}");
    assert!(out.contains("merged into local main."), "out={out}");
    assert!(
        err.contains(&format!("Kept checkout {}: ", wt.display()))
            && err.contains("nested Git repository"),
        "expected nested Git repository Kept checkout notice for .GIT, got: {err}"
    );
    assert!(
        nested_repo.join(".GIT").exists(),
        "nested .GIT repo must be preserved"
    );
    assert_eq!(
        fs::read_to_string(nested_repo.join("keep.txt")).unwrap(),
        "do not delete\n"
    );
}

#[test]
fn auto_removal_protects_uncommitted_working_topics_and_rejects_corrupt_working_tickets() {
    // 1. An uncommitted ticket in `tasks/` specifying `Topic: task/mrg-1` must
    //    prevent post-merge auto-removal from deleting the task checkout.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let wt = setup_committed_task_worktree(
            &repo,
            &home,
            &tmp,
            "Working topic",
            "wt-working-topic",
            "feat.txt",
            "feat\n",
        );

        fs::write(
            repo.join("tasks/MRG-2 Followup.md"),
            "# MRG-2: Followup\n\nStatus: open\nTopic: TASK/MRG-1\n\n## Description\n\nTargets task/mrg-1.\n",
        )
        .unwrap();

        let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 0, "stderr={err}");
        assert!(out.contains("merged into local main."), "out={out}");
        assert!(
            err.contains(&format!("Kept checkout {}: ", wt.display()))
                && err.contains(
                    "branch is the recorded destination for MRG-2; retarget that task first"
                ),
            "expected uncommitted working topic to protect checkout, got: {err}"
        );
        assert!(
            wt.exists(),
            "task worktree must be kept when an uncommitted working ticket targets its branch"
        );
    }

    // 2. An uncommitted corrupt/conflicted sibling ticket in `tasks/` must cause
    //    `recorded_topics()` to fail closed and preserve the task checkout.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let wt = setup_committed_task_worktree(
            &repo,
            &home,
            &tmp,
            "Corrupt sibling",
            "wt-corrupt-sibling",
            "feat.txt",
            "feat\n",
        );

        fs::write(
            repo.join("tasks/MRG-2 Conflicted.md"),
            "# MRG-2: Conflicted\n\n<<<<<<< HEAD\nStatus: open\nTopic: task/mrg-1\n=======\nStatus: open\n>>>>>>> other\n",
        )
        .unwrap();

        let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 0, "stderr={err}");
        assert!(out.contains("merged into local main."), "out={out}");
        assert!(
            err.contains(&format!("Kept checkout {}: ", wt.display()))
                && err.contains("merge conflict"),
            "expected corrupt working ticket to fail closed during auto-removal, got: {err}"
        );
        assert!(
            wt.exists(),
            "task worktree must be kept when working_topics encounters conflict markers"
        );
    }
}

#[test]
fn auto_removal_fails_closed_on_committed_conflict_markers() {
    assert_auto_removal_fails_closed_after_mutation(
        "Conflict markers",
        |repo, ticket_path, _| {
            fs::write(
                ticket_path,
                "# MRG-1: Conflict markers\n\n<<<<<<< HEAD\nStatus: merged\n=======\nStatus: open\nTopic: other\n>>>>>>> branch\n",
            )
            .unwrap();
            let tasks_dir = repo.join("tasks");
            run_git(&tasks_dir, &["add", "."]);
            run_git(
                &tasks_dir,
                &["commit", "-m", "corrupt ticket with conflict"],
            );
        },
        "merge conflict",
    );
}

#[test]
fn auto_removal_fails_closed_on_duplicate_ticket_file() {
    assert_auto_removal_fails_closed_after_mutation(
        "Duplicate ticket",
        |repo, _, _| {
            fs::write(
                repo.join("tasks/MRG-1 Duplicate copy.md"),
                "# MRG-1: Duplicate copy\n\nStatus: merged\n",
            )
            .unwrap();
        },
        "expected one MRG-1 task",
    );
}

#[test]
fn auto_removal_fails_closed_on_invalid_utf8_ticket() {
    assert_auto_removal_fails_closed_after_mutation(
        "Invalid utf8",
        |_, ticket_path, _| {
            fs::write(ticket_path, [0xff, 0xfe, 0x00]).unwrap();
        },
        "UTF-8",
    );
}

#[test]
fn auto_removal_fails_closed_on_missing_checked_out_ticket() {
    assert_auto_removal_fails_closed_after_mutation(
        "Missing file",
        |_, ticket_path, _| {
            fs::remove_file(ticket_path).unwrap();
        },
        "missing from the shared checkout",
    );
}

#[test]
fn auto_removal_fails_closed_on_rewound_destination_branch() {
    assert_auto_removal_fails_closed_after_mutation(
        "Rewound dest",
        |repo, _, _| {
            let parent = run_git(repo, &["rev-parse", "main~1"]).trim().to_owned();
            run_git(repo, &["update-ref", "refs/heads/main", &parent]);
        },
        "branch is not merged into local main",
    );
}

#[test]
fn auto_removal_fails_closed_on_moved_source_branch() {
    assert_auto_removal_fails_closed_after_mutation(
        "Moved source",
        |_, _, wt| {
            fs::write(wt.join("extra.txt"), "extra\n").unwrap();
            run_git(wt, &["add", "extra.txt"]);
            run_git(wt, &["commit", "-m", "extra commit"]);
        },
        "refs/heads/task/mrg-1",
    );
}

#[test]
fn auto_removal_fails_closed_when_tasks_ref_is_locked() {
    assert_auto_removal_fails_closed_when_ref_locked("refs/heads/tasks");
}

#[test]
fn auto_removal_fails_closed_when_dest_ref_is_locked() {
    assert_auto_removal_fails_closed_when_ref_locked("refs/heads/main");
}

#[test]
fn auto_removal_fails_closed_when_source_ref_is_locked() {
    assert_auto_removal_fails_closed_when_ref_locked("refs/heads/task/mrg-1");
}

#[test]
fn auto_removal_waits_for_transient_merge_lock_and_removes_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let wt = setup_committed_task_worktree(
        &repo,
        &home,
        &tmp,
        "Transient merge lock",
        "wt-transient-lock",
        "feat.txt",
        "feat\n",
    );

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let merge_lock_path = state_dir.join("merge.lock");
    let lease_path = checkout_use_lock_path(&state_dir, "MRG-1");

    let done = Arc::new(AtomicBool::new(false));
    let done_for_cb = Arc::clone(&done);
    let (handle_tx, handle_rx) = std::sync::mpsc::channel();

    let mut out = TriggerWriter::new("merged into local ", move || {
        // Hold `merge.lock` exclusively right before `auto_remove_merged_checkout`
        // starts, simulating a sibling worker acquiring `merge.lock` after
        // `publish_merge` releases it.
        let merge_lock = StateLock::try_exclusive(&merge_lock_path).unwrap();
        let handle = std::thread::spawn(move || {
            // `auto_remove_merged_checkout` acquires the checkout-use lease
            // before waiting on `merge.lock`. Wait until it holds the lease
            // (or finishes early on regression), verify it remains blocked on
            // `merge.lock`, then release `merge.lock`.
            wait_until(
                Duration::from_secs(15),
                "auto_remove_merged_checkout holding checkout lease while waiting on merge.lock",
                || {
                    probe_lock_held(&lease_path).unwrap_or(false)
                        || done_for_cb.load(Ordering::Acquire)
                },
            );
            let entered = probe_lock_held(&lease_path).unwrap_or(false);
            let still_waiting = if entered {
                std::thread::sleep(Duration::from_millis(50));
                probe_lock_held(&lease_path).unwrap_or(false)
            } else {
                false
            };
            drop(merge_lock);
            entered && still_waiting
        });
        handle_tx.send(handle).unwrap();
    });
    let mut err_buf = Vec::new();
    let merge_res = merge_task_with_presentation_and_cwd(
        &opened,
        &env,
        &mut store,
        &repo,
        1,
        None,
        &test_sig_env(),
        &mut out,
        &mut err_buf,
        Presentation::default(),
        Presentation::default(),
    );
    done.store(true, Ordering::Release);
    let observed_wait = handle_rx
        .try_recv()
        .ok()
        .map(|releaser| releaser.join().unwrap())
        .unwrap_or(false);

    merge_res.expect("merge_task must succeed");
    let out_str = out.into_string();
    let err_str = String::from_utf8_lossy(&err_buf);
    assert!(out_str.contains("merged into local main."), "out={out_str}");
    assert!(
        observed_wait,
        "expected auto_remove_merged_checkout to hold checkout lease and wait while merge.lock was held; stderr={err_str}"
    );
    assert!(
        !err_str.contains("Kept checkout"),
        "expected merged checkout to be removed cleanly, got: {err_str}"
    );
    assert!(
        !wt.exists(),
        "merged task worktree must be removed once transient merge.lock is released"
    );
}
