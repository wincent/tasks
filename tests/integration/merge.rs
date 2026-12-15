use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::common::make_fifo;
use crate::fixtures::{
    ChildGuard, add_task_worktree, apply_cleanup, clean_env, init_tasks_repo, invoke_cli,
    merge_task, run_git, tasks_cmd, test_sig_env, wait_until, write_hook,
};
use tasks::cli::workflow::{TaskSessionRecord, read_task_session, write_task_session};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::{
    ExpectedWorktreePaths, describe_changes, read_head, reference_exact, remove_worktree_with_cwd,
    status_and_index_audit,
};
use tasks::state::{StateLock, probe_lock_held, repo_state_dir};
use tasks::store::{TaskStore, metadata_lock_path};
use tasks::terminal::Presentation;
use tasks::transactions::{RefTransaction, commit_buffer};
use tasks::worktrees::ActorSignature;
use tempfile::TempDir;

struct PausedPhase2Merge {
    repo: PathBuf,
    home: PathBuf,
    hook_go: PathBuf,
    child: ChildGuard,
}

/// Initialize a repo with a diverged task 1 (plus optional extra tasks) and a
/// `pre-merge-commit` hook that pauses right before `publish_merge` Phase 2,
/// spawning `tasks merge 1` and waiting until the hook signals readiness.
fn setup_phase2_paused_merge(
    tmp: &TempDir,
    title: &str,
    extra_tasks: &[(&str, &str)],
    wt_name: &str,
    task_file: &str,
    task_content: &str,
    hooks_dir_name: &str,
) -> PausedPhase2Merge {
    let (repo, home) = init_tasks_repo(tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", title, "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    for &(extra_title, extra_body) in extra_tasks {
        let (code, _, err) =
            invoke_cli(&repo, &home, &["create", extra_title, "--body", extra_body]);
        assert_eq!(code, 0, "{err}");
    }

    let wt = add_task_worktree(&repo, tmp, wt_name, "task/mrg-1", "main");
    fs::write(wt.join(task_file), task_content).unwrap();
    run_git(&wt, &["add", task_file]);
    run_git(&wt, &["commit", "-m", "task commit"]);

    // Diverge `main` so a 3-way merge runs `pre-merge-commit` right before Phase 2.
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "main commit"]);

    let hook_ready = home.join(format!("{hooks_dir_name}-ready"));
    let hook_go = home.join(format!("{hooks_dir_name}-go"));
    let hooks_dir = home.join(hooks_dir_name);
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    write_hook(
        &hooks_dir,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\nset -e\ntouch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.01; done\n",
            hook_ready.display(),
            hook_go.display(),
        ),
    );

    let mut child = ChildGuard::new(
        tasks_cmd(&repo, &home)
            .args(["merge", "1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tasks merge 1"),
    );

    wait_until(Duration::from_secs(15), "pre-merge-commit ready", || {
        if let Some(status) = child.try_wait().expect("try_wait tasks merge 1") {
            panic!("tasks merge 1 exited early ({status}) before pre-merge-commit became ready");
        }
        hook_ready.exists()
    });

    PausedPhase2Merge {
        repo,
        home,
        hook_go,
        child,
    }
}

fn setup_task_worktree_commit(
    tmp: &TempDir,
    title: &str,
    wt_name: &str,
    file: &str,
    content: &str,
    commit_msg: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    let (repo, home) = init_tasks_repo(tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", title, "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let wt = add_task_worktree(&repo, tmp, wt_name, "task/mrg-1", "main");
    fs::write(wt.join(file), content).unwrap();
    run_git(&wt, &["add", file]);
    run_git(&wt, &["commit", "-m", commit_msg]);
    (repo, home, wt)
}

#[test]
fn merge_rejects_assume_unchanged_in_task_checkout_and_marks_blocked() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, wt) =
        setup_task_worktree_commit(&tmp, "Assume valid", "wt-av", "f.txt", "v1\n", "add f");
    run_git(&wt, &["update-index", "--assume-unchanged", "f.txt"]);

    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("assume-unchanged") && err.contains("f.txt"),
        "expected assume-unchanged refusal, got: {err}"
    );
    assert!(err.contains("MRG-1 needs attention:"), "{err}");
    assert!(err.contains("Retry with `tasks merge 1`"), "{err}");
}

#[test]
fn merge_ff_rejects_invalid_value_and_forces_merge_commit_when_off() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, _wt) =
        setup_task_worktree_commit(&tmp, "FF config", "wt-ff", "ff.txt", "ff\n", "ff work");

    // Bogus value errors and marks blocked.
    run_git(&repo, &["config", "merge.ff", "bogus"]);
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("merge.ff:") && err.contains("invalid boolean"),
        "expected merge.ff parse error, got: {err}"
    );

    // `merge.ff=off` produces a 2-parent merge commit even though fast-forwardable.
    run_git(&repo, &["config", "merge.ff", "off"]);
    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out} err={err}");
    let parents = run_git(&repo, &["rev-list", "--parents", "-n", "1", "main"]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "merge.ff=off must create a 2-parent merge commit, got: {parents}"
    );
    let subj = run_git(&repo, &["log", "-1", "--format=%s", "main"]);
    assert_eq!(subj.trim(), "Merge MRG-1: FF config");
}

#[test]
fn merge_rejects_uninferrable_branch_reserved_topic_and_missing_recorded_topic() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Reserved topic", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    // Cannot infer task from main branch.
    let (code, _, err) = invoke_cli(&repo, &home, &["merge"]);
    assert_eq!(code, 1);
    assert_eq!(
        err.trim(),
        "tasks: cannot infer task from current branch; use `tasks merge NUMBER`"
    );

    // Commit a reserved `Topic: TASK/bad` directly onto `refs/heads/tasks`.
    let tasks_dir = repo.join("tasks");
    let task_file = tasks_dir.join("MRG-1 Reserved topic.md");
    let content = fs::read_to_string(&task_file).unwrap();
    let with_reserved = content.replace("Status: open\n", "Status: open\nTopic: TASK/bad\n");
    fs::write(&task_file, with_reserved).unwrap();
    run_git(&tasks_dir, &["add", "."]);
    run_git(&tasks_dir, &["commit", "-m", "set reserved topic"]);

    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("reserved task/ branch namespace"),
        "expected reserved namespace error, got: {err}"
    );

    // Missing recorded topic guidance.
    let with_missing = fs::read_to_string(&task_file)
        .unwrap()
        .replace("Topic: TASK/bad\n", "Topic: topic/gone\n");
    fs::write(&task_file, with_missing).unwrap();
    run_git(&tasks_dir, &["add", "."]);
    run_git(&tasks_dir, &["commit", "-m", "set missing topic"]);
    let _wt = add_task_worktree(&repo, &tmp, "wt-m", "task/mrg-1", "main");
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("recorded topic \"topic/gone\" is missing; restore it before continuing"),
        "expected missing topic guidance, got: {err}"
    );
}

#[test]
fn dirty_tasks_preflight_before_publish_and_post_publish_metadata_error_wrapping() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Metadata pin", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let wt = add_task_worktree(&repo, &tmp, "wt-meta", "task/mrg-1", "main");
    fs::write(wt.join("m.txt"), "work\n").unwrap();
    run_git(&wt, &["add", "m.txt"]);
    run_git(&wt, &["commit", "-m", "work"]);

    let tasks_dir = repo.join("tasks");
    let task_file = tasks_dir.join("MRG-1 Metadata pin.md");
    let orig = fs::read_to_string(&task_file).unwrap();

    // 1. Dirty `tasks/` file MUST fail BEFORE `main` is updated!
    fs::write(&task_file, format!("{orig}\nDirty edit\n")).unwrap();
    let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("uncommitted changes"),
        "expected dirty tasks preflight error, got: {err}"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "main"]).trim(),
        before_main,
        "main must NOT move when tasks/ has uncommitted changes"
    );

    // Restore clean `tasks/` file.
    fs::write(&task_file, &orig).unwrap();

    // 2. Post-publish metadata write failure (simulated by `post-merge` dirtying `tasks/` right
    //    after `tx.commit()` published `main`) wraps with `<ID> is in local <target>, but
    //    recording the result failed; rerun `tasks merge <N>``.
    let hooks_dir = home.join("hooks");
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    write_hook(
        &hooks_dir,
        "post-merge",
        &format!(
            "#!/bin/sh\nprintf '\\ndirtied-after-publish\\n' >> '{}'\n",
            task_file.display()
        ),
    );
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains(
            "MRG-1 is in local main, but recording the result failed; rerun `tasks merge 1`"
        ),
        "expected wrapped post-publish metadata error, got: {err}"
    );
    assert_ne!(
        run_git(&repo, &["rev-parse", "main"]).trim(),
        before_main,
        "main was already published"
    );
}

#[test]
fn already_ancestor_dirty_checkout_and_clear_stale_claim_reason() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Already in main", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let wt = add_task_worktree(&repo, &tmp, "wt-anc", "task/mrg-1", "main");

    // Dirty the task checkout AND enable `merge.verifySignatures=true` on an unsigned commit:
    // Because task/mrg-1 is ALREADY an ancestor of main, neither should fail!
    fs::write(wt.join("dirty.txt"), "uncommitted\n").unwrap();
    run_git(&repo, &["config", "merge.verifySignatures", "true"]);

    // Seed a stale `reason` in `claim-1.json` for matching branch `refs/heads/task/mrg-1`.
    let opened = open_fail_closed(&repo, &clean_env(&home), &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: wt.display().to_string(),
            branch: "refs/heads/task/mrg-1".to_string(),
            reason: "stale previous failure".to_string(),
            ..Default::default()
        },
    )
    .unwrap();

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out} err={err}");
    assert!(
        out.contains("MRG-1 (Already in main) merged into local main."),
        "out={out}"
    );
    assert!(
        err.contains(&format!("Kept checkout {}: ", wt.display())),
        "dirty already-merged checkout should print Kept checkout, got: {err}"
    );
    assert!(wt.exists(), "dirty checkout must be kept");

    let env = clean_env(&home);
    let store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(store.read(1).unwrap().status, "merged");
    let rec = read_task_session(&state_dir, 1).unwrap().unwrap();
    assert!(
        rec.reason.is_empty(),
        "stale claim-1.json reason must be cleared on merge: {rec:?}"
    );
}

#[test]
fn crash_recovery_staged_only_destination_and_untracked_dir_trailing_slash() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Crash recovery", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let wt = add_task_worktree(&repo, &tmp, "wt-cr", "task/mrg-1", "main");
    fs::write(wt.join("recovered.txt"), "from task\n").unwrap();
    run_git(&wt, &["add", "recovered.txt"]);
    run_git(&wt, &["commit", "-m", "add recovered"]);

    // 1. Untracked directory in `describe_changes` has trailing `/`:
    fs::create_dir_all(repo.join("untracked_dir")).unwrap();
    fs::write(repo.join("untracked_dir/file.txt"), "hi\n").unwrap();
    {
        let opened = open_fail_closed(&repo, &clean_env(&home), &OpenHooks::default()).unwrap();
        let (changes, _) = status_and_index_audit(&opened, false, None).unwrap();
        let desc = describe_changes(&changes);
        assert!(
            desc.contains("\"untracked_dir/\""),
            "expected untracked directory with trailing slash in describe_changes, got: {desc}"
        );
    }
    fs::remove_dir_all(repo.join("untracked_dir")).unwrap();

    // 2. Unrelated staged-only change on destination fails cleanly with `unrelated staged changes`.
    fs::write(repo.join("unrelated.txt"), "other\n").unwrap();
    run_git(&repo, &["add", "unrelated.txt"]);
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("unrelated staged changes"),
        "expected unrelated staged changes refusal, got: {err}"
    );
    run_git(&repo, &["rm", "-f", "unrelated.txt"]);

    // 3. Staged-only change on destination matching the exact merged tree completes crash recovery!
    fs::write(repo.join("recovered.txt"), "from task\n").unwrap();
    run_git(&repo, &["add", "recovered.txt"]);
    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "crash recovery merge failed: out={out} err={err}");
    assert!(out.contains("merged into local main."), "out={out}");
    assert_eq!(
        fs::read_to_string(repo.join("recovered.txt")).unwrap(),
        "from task\n"
    );
}

#[test]
fn primary_checkout_and_foreign_worktree_merge_handling() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Primary task", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    // Put task branch on the PRIMARY checkout and merge into an unchecked-out branch `main`!
    run_git(&repo, &["checkout", "-b", "task/mrg-1"]);
    fs::write(repo.join("primary.txt"), "from primary\n").unwrap();
    run_git(&repo, &["add", "primary.txt"]);
    run_git(&repo, &["commit", "-m", "primary work"]);

    // Foreign repo path passed to `--worktree` must be rejected!
    let foreign = home.join("foreign");
    fs::create_dir(&foreign).unwrap();
    run_git(&foreign, &["init", "-b", "task/mrg-1"]);
    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &["merge", "1", "--worktree", foreign.to_str().unwrap()],
    );
    assert_eq!(code, 1);
    assert!(
        err.contains("is not a registered MRG-1 checkout"),
        "expected foreign --worktree rejection, got: {err}"
    );

    // Merging from primary checkout succeeds and keeps primary checkout with `Kept checkout`!
    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out} err={err}");
    assert!(out.contains("merged into local main."), "out={out}");
    assert!(
        err.contains(&format!("Kept checkout {}: ", repo.display()))
            && err.contains("not an unlocked linked task checkout"),
        "expected primary checkout Kept checkout notice, got: {err}"
    );
    assert!(repo.exists());
}

#[test]
fn merge_preflight_invalid_status_rejects_before_mutating_main() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Bad status", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-bad-status", "task/mrg-1", "main");
    fs::write(wt.join("work.txt"), "work\n").unwrap();
    run_git(&wt, &["add", "work.txt"]);
    run_git(&wt, &["commit", "-m", "task work"]);

    // Corrupt `Status:` on `refs/heads/tasks` cleanly (so `tasks/` worktree is clean,
    // `read_working` succeeds, and only `parse_status` rejects).
    let tasks_wt = repo.join("tasks");
    let ticket = tasks_wt.join("MRG-1 Bad status.md");
    let orig = fs::read_to_string(&ticket).unwrap();
    let bad = orig.replacen("Status: open", "Status: bogus", 1);
    assert_ne!(orig, bad);
    fs::write(&ticket, bad).unwrap();
    run_git(&tasks_wt, &["add", "."]);
    run_git(&tasks_wt, &["commit", "-m", "corrupt status"]);

    let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1, "merge must fail on invalid Status:; err={err}");
    assert!(
        err.contains(
            "expected exactly one Status: open, active, blocked, done, merged, or closed line"
        ),
        "expected parse_status diagnostic, got: {err}"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "main"]).trim(),
        before_main,
        "main must remain untouched when preflight Status: validation fails"
    );
}

#[test]
fn merge_failure_surfaces_secondary_session_and_blocked_status_errors() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &["create", "Secondary blocked", "--body", "b"],
    );
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-sec", "task/mrg-1", "main");
    fs::write(wt.join("t1.txt"), "t1\n").unwrap();
    run_git(&wt, &["add", "t1.txt"]);
    run_git(&wt, &["commit", "-m", "t1"]);
    fs::write(repo.join("m1.txt"), "m1\n").unwrap();
    run_git(&repo, &["add", "m1.txt"]);
    run_git(&repo, &["commit", "-m", "m1"]);

    // Have `pre-merge-commit` obstruct `write_task_session` (by creating a directory at
    // `<state_dir>/claim-1.json`) AND dirty the task file in `repo/tasks/` (causing
    // `commit_status_for_topic(..., "blocked", ...)` to fail), then exit 1.
    // Both secondary errors must be surfaced rather than silently discarded!
    let state_dir = tasks::state::repo_state_dir(&repo.join(".git"));
    let claim_path = state_dir.join("claim-1.json");
    let tasks_wt = repo.join("tasks");
    let hooks_dir = home.join("hooks-sec");
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    write_hook(
        &hooks_dir,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\nmkdir -p '{}'\nprintf 'dirty\\n' >> '{}/MRG-1 Secondary blocked.md'\nexit 1\n",
            claim_path.display(),
            tasks_wt.display()
        ),
    );

    let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert_eq!(run_git(&repo, &["rev-parse", "main"]).trim(), before_main);
    assert!(
        err.contains("MRG-1 needs attention:"),
        "expected primary merge error, got:\n{err}"
    );
    assert!(
        err.contains("claim-1.json") || err.contains("directory") || err.contains("Directory"),
        "expected surfaced secondary write_task_session error, got:\n{err}"
    );
    assert!(
        err.contains("uncommitted changes") || err.contains("dirty"),
        "expected surfaced secondary commit_status_for_topic error, got:\n{err}"
    );
}

#[test]
fn merge_and_remove_worktree_block_intent_to_add_files() {
    // 1. Source task checkout with `git add -N` file blocks `tasks merge` and preserves the file.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "ITA");
        let (code, _, err) = invoke_cli(&repo, &home, &["create", "Source intent", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-source-ita", "task/ita-1", "main");
        fs::write(wt.join("committed.txt"), "ok\n").unwrap();
        run_git(&wt, &["add", "committed.txt"]);
        run_git(&wt, &["commit", "-m", "committed work"]);

        let intent_file = wt.join("wip-intent.txt");
        fs::write(&intent_file, "do not lose me\n").unwrap();
        run_git(&wt, &["add", "-N", "wip-intent.txt"]);

        let main_before = run_git(&repo, &["rev-parse", "main"]);
        let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
        assert_ne!(code, 0, "merge must refuse source checkout with git add -N");
        assert!(
            err.contains("worktree is dirty:"),
            "expected dirty worktree error, got: {err}"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "main"]),
            main_before,
            "main must remain unchanged"
        );
        assert!(wt.exists(), "source checkout must be preserved");
        assert_eq!(
            fs::read_to_string(&intent_file).unwrap(),
            "do not lose me\n",
            "git add -N file must be preserved"
        );
    }

    // 2. Destination (`main`) checkout with `git add -N` file blocks `tasks merge`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "ITA");
        let (code, _, err) = invoke_cli(&repo, &home, &["create", "Dest intent", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-dest-ita", "task/ita-1", "main");
        fs::write(wt.join("feat.txt"), "ok\n").unwrap();
        run_git(&wt, &["add", "feat.txt"]);
        run_git(&wt, &["commit", "-m", "feat"]);

        let dest_intent = repo.join("dest-intent.txt");
        fs::write(&dest_intent, "local wip on main\n").unwrap();
        run_git(&repo, &["add", "-N", "dest-intent.txt"]);

        let main_before = run_git(&repo, &["rev-parse", "main"]);
        let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
        assert_ne!(
            code, 0,
            "merge must refuse destination checkout with git add -N"
        );
        assert!(
            err.contains("worktree is dirty: main"),
            "expected dirty destination error, got: {err}"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "main"]),
            main_before,
            "main must remain unchanged"
        );
        assert_eq!(
            fs::read_to_string(&dest_intent).unwrap(),
            "local wip on main\n"
        );
    }

    // 3. Direct `remove_worktree_with_cwd` refuses a worktree with a `git add -N` file.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "ITA");
        let wt = add_task_worktree(&repo, &tmp, "wt-rm-ita", "task/ita-1", "main");
        let intent_file = wt.join("keep-me.txt");
        fs::write(&intent_file, "precious\n").unwrap();
        run_git(&wt, &["add", "-N", "keep-me.txt"]);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let wt_open = open_fail_closed(&wt, &env, &OpenHooks::default()).unwrap();
        let head = read_head(&wt_open).unwrap();
        let exp = ExpectedWorktreePaths {
            git_dir: wt_open.git_dir.clone(),
            common_dir: wt_open.common_dir.clone(),
            work_dir: wt.clone(),
        };
        let err = remove_worktree_with_cwd(
            &opened,
            &env,
            "wt-rm-ita",
            &exp,
            &head,
            true,
            Some(tmp.path()),
        )
        .unwrap_err();
        assert!(
            err.contains("untracked") && err.contains("keep-me.txt"),
            "expected untracked keep-me.txt refusal, got: {err}"
        );
        assert_eq!(fs::read_to_string(&intent_file).unwrap(), "precious\n");
    }
}

#[test]
fn merge_reports_invalid_checkout_when_nested_worktree_loses_git_file() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join(".gitignore"), ".agent-worktrees/\n").unwrap();
    run_git(&repo, &["add", ".gitignore"]);
    run_git(&repo, &["commit", "-m", "ignore agent worktrees"]);

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Broken nested wt", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-1", "task/mrg-1", "main");
    fs::write(wt.join("feat.txt"), "feat\n").unwrap();
    run_git(&wt, &["add", "feat.txt"]);
    run_git(&wt, &["commit", "-m", "feat"]);

    // Create a linked worktree nested under `.agent-worktrees/` and remove only its
    // `.git` file, leaving the checkout directory and `<common_dir>/worktrees/<name>`
    // intact (simulating a broken nested checkout or mid-`remove_dir_all` window).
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
    assert!(
        repo.join(".git/worktrees/broken-nested").is_dir(),
        "expected worktree admin dir to remain"
    );

    let main_before = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();

    // Pass `--worktree` so `find_checkout` selects `wt` directly and exercises
    // `find_destination_checkout_once` (matching `tasks run` / `tasks merge --worktree`).
    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &["merge", "1", "--worktree", wt.to_str().unwrap()],
    );
    assert_ne!(
        code, 0,
        "merge must fail when a registered worktree is invalid"
    );
    assert!(
        !err.contains("checked out in multiple worktrees"),
        "broken nested worktree must not be misdiagnosed as duplicate destination checkout: {err}"
    );
    assert!(
        err.contains("cannot locate main with invalid checkout ")
            && err.contains(&broken_wt.display().to_string())
            && err.contains("inspect `git worktree list`"),
        "expected invalid checkout error referencing {}, got: {err}",
        broken_wt.display()
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "main"]).trim(),
        main_before,
        "main must remain unchanged when destination checkout inspection fails"
    );
}

#[test]
fn publish_merge_phase2_waits_for_metadata_lock_and_catches_up_to_unrelated_store_advance() {
    // Metadata lock + `refs/heads/tasks.lock` held right as `publish_merge`
    // enters Phase 2 (the exact race window between Worker A's
    // `commit_status_for_topic` and Worker B's Phase 2 `RefTransaction::prepare`):
    // Phase 2 waits on `metadata_lock_path` after acquiring `merge.lock`, then
    // catches up to the unrelated `refs/heads/tasks` advance without failing or
    // marking the task `blocked`.
    let tmp = TempDir::new().unwrap();
    let mut paused = setup_phase2_paused_merge(
        &tmp,
        "Worker B task",
        &[("Worker A task", "a")],
        "wt-phase2-meta",
        "worker-b.txt",
        "worker b\n",
        "hooks-phase2-meta",
    );

    let before_main = run_git(&paused.repo, &["rev-parse", "main"])
        .trim()
        .to_owned();
    let env = clean_env(&paused.home);
    let opened = open_fail_closed(&paused.repo, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let merge_lock_path = state_dir.join("merge.lock");
    let meta_lock_path = metadata_lock_path(&opened.common_dir);

    // Hold `metadata_lock` AND a prepared `RefTransaction` on `refs/heads/tasks`
    // (committing an unrelated update to MRG-2), then release `pre-merge-commit`
    // so `tasks merge 1` enters Phase 2.
    let held_meta_lock = StateLock::try_exclusive(&meta_lock_path).unwrap();
    let tasks_head = reference_exact(&opened, "refs/heads/tasks")
        .unwrap()
        .id
        .unwrap();
    let base_tree = opened
        .repo
        .find_commit(tasks_head)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let updated_task2 = "# MRG-2: Worker A task\n\nStatus: merged\n\n## Description\n\na\n";
    let blob2 = opened
        .repo
        .write_blob(updated_task2.as_bytes())
        .unwrap()
        .detach();
    let new_tree = tasks::transactions::edit_tree(
        &opened,
        Some(base_tree),
        &[tasks::transactions::TreeEdit {
            path: "MRG-2 Worker A task.md".to_string(),
            entry: Some((blob2, 0o100644)),
        }],
    )
    .unwrap();
    let actor = ActorSignature {
        name: "Worker A".into(),
        email: "worker-a@example.invalid".into(),
        unix_seconds: 1_700_000_200,
        offset_minutes: 0,
    };
    let payload = commit_buffer(
        &opened,
        new_tree,
        &[tasks_head],
        &actor,
        &actor,
        "chore: record merged for MRG-2\n",
    )
    .unwrap();
    let parsed = gix::objs::CommitRef::from_bytes(&payload, opened.repo.object_hash()).unwrap();
    let new_tasks_commit = opened
        .repo
        .write_object(gix::objs::Commit::try_from(parsed).unwrap())
        .unwrap()
        .detach();
    let mut expected = BTreeMap::new();
    expected.insert("refs/heads/tasks".to_string(), Some(tasks_head));
    let tasks_tx = RefTransaction::prepare(
        &opened,
        Some("refs/heads/tasks"),
        Some(new_tasks_commit),
        &expected,
        Some(actor),
        "chore: record merged for MRG-2",
    )
    .unwrap();

    fs::write(&paused.hook_go, "go\n").unwrap();

    // Wait until `tasks merge 1` enters Phase 2 (`merge.lock` held while blocked
    // on `metadata_lock`).
    wait_until(
        Duration::from_secs(15),
        "worker B acquiring merge.lock in Phase 2",
        || {
            if let Some(status) = paused.child.try_wait().expect("try_wait tasks merge 1") {
                panic!("tasks merge 1 exited early ({status}) before acquiring merge.lock");
            }
            probe_lock_held(&merge_lock_path).unwrap_or(false)
        },
    );
    assert_eq!(
        run_git(&paused.repo, &["rev-parse", "main"]).trim(),
        before_main,
        "main must not advance while metadata_lock is held"
    );

    // Publish Worker A's metadata update and mirror `tasks/` worktree before
    // dropping `metadata_lock`.
    tasks_tx.commit().unwrap();
    fs::write(
        paused.repo.join("tasks/MRG-2 Worker A task.md"),
        updated_task2,
    )
    .unwrap();
    run_git(
        &paused.repo.join("tasks"),
        &["reset", "--mixed", "-q", "HEAD"],
    );
    drop(held_meta_lock);

    let out = paused.child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tasks merge 1 must succeed after metadata_lock contention:\nstdout={stdout}\nstderr={stderr}"
    );
    assert_eq!(
        fs::read_to_string(paused.repo.join("worker-b.txt")).unwrap(),
        "worker b\n"
    );
    let store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(store.read(1).unwrap().status, "merged");
    assert_eq!(store.read(2).unwrap().status, "merged");
}

#[test]
fn publish_merge_phase2_retries_transient_external_store_ref_lock() {
    // External transient `refs/heads/tasks.lock` held WITHOUT `metadata_lock`
    // (simulating an external `git` process): Phase 2 retries `RefTxError::Locked`
    // cleanly until the external lock clears.
    let tmp = TempDir::new().unwrap();
    let mut paused = setup_phase2_paused_merge(
        &tmp,
        "External lock",
        &[],
        "wt-ext-lock",
        "ext.txt",
        "ext\n",
        "hooks-ext-lock",
    );

    let env = clean_env(&paused.home);
    let opened = open_fail_closed(&paused.repo, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let merge_lock_path = state_dir.join("merge.lock");
    let meta_lock_path = metadata_lock_path(&opened.common_dir);

    // Hold ONLY `refs/heads/tasks.lock` (no `metadata_lock`), then let Phase 2 proceed.
    let tasks_head = reference_exact(&opened, "refs/heads/tasks")
        .unwrap()
        .id
        .unwrap();
    let mut expected = BTreeMap::new();
    expected.insert("refs/heads/tasks".to_string(), Some(tasks_head));
    let ext_lock = RefTransaction::lock_refs(&opened, &expected).unwrap();

    fs::write(&paused.hook_go, "go\n").unwrap();

    // Wait until `tasks merge 1` holds BOTH `merge.lock` and `metadata_lock`,
    // proving it has entered the Phase 2 `RefTransaction::prepare` retry loop.
    wait_until(
        Duration::from_secs(15),
        "worker entering Phase 2 with both merge.lock and metadata_lock",
        || {
            if let Some(status) = paused.child.try_wait().expect("try_wait tasks merge 1") {
                panic!("tasks merge 1 exited early ({status}) before holding both Phase 2 locks");
            }
            probe_lock_held(&merge_lock_path).unwrap_or(false)
                && probe_lock_held(&meta_lock_path).unwrap_or(false)
        },
    );
    assert!(
        paused
            .child
            .try_wait()
            .expect("try_wait tasks merge 1 before releasing ext_lock")
            .is_none(),
        "tasks merge 1 must still be alive while waiting on external refs/heads/tasks.lock"
    );
    drop(ext_lock);

    let out = paused.child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tasks merge 1 must retry transient external refs/heads/tasks.lock:\nstdout={stdout}\nstderr={stderr}"
    );
    assert_eq!(
        fs::read_to_string(paused.repo.join("ext.txt")).unwrap(),
        "ext\n"
    );
    let store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(store.read(1).unwrap().status, "merged");
}

#[test]
fn concurrent_merges_with_metadata_commits_create_and_cleanup_do_not_contend_or_deadlock() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "CON");

    // Tasks 1..=4 will merge concurrently; task 5 is an unrelated ticket whose
    // status is continuously toggled; task 6 is an already-merged branch/worktree
    // targeted by concurrent `tasks cleanup --apply`.
    for i in 1..=6 {
        let (code, _, err) = invoke_cli(
            &repo,
            &home,
            &["create", &format!("Task {i}"), "--body", "b"],
        );
        assert_eq!(code, 0, "{err}");
    }

    for i in 1..=4 {
        let wt = add_task_worktree(
            &repo,
            &tmp,
            &format!("wt-con-{i}"),
            &format!("task/con-{i}"),
            "main",
        );
        let file = format!("con-{i}.txt");
        fs::write(wt.join(&file), format!("from task {i}\n")).unwrap();
        run_git(&wt, &["add", &file]);
        run_git(&wt, &["commit", "-m", &format!("task {i}")]);
    }

    // Task 6 already points at `main` (merged), ready for `cleanup --apply`
    // to remove both its worktree and its branch concurrently.
    let _wt6_cleanup = add_task_worktree(&repo, &tmp, "wt-con-6-clean", "task/con-6", "main");

    let stop = Arc::new(AtomicBool::new(false));
    let start_barrier = Arc::new(std::sync::Barrier::new(6));

    // Thread A: continuously commit status updates and create tasks concurrently.
    let stop_meta = Arc::clone(&stop);
    let barrier_meta = Arc::clone(&start_barrier);
    let repo_meta = repo.clone();
    let home_meta = home.clone();
    let meta_handle = std::thread::spawn(move || -> Result<usize, String> {
        let env = clean_env(&home_meta);
        let opened = open_fail_closed(&repo_meta, &env, &OpenHooks::default())?;
        let mut store = TaskStore::open(&opened, &env)?;
        let sig = test_sig_env();
        barrier_meta.wait();
        let mut ops = 0usize;
        while !stop_meta.load(Ordering::Relaxed) || ops < 4 {
            let status = if ops.is_multiple_of(2) {
                "active"
            } else {
                "open"
            };
            store.commit_status_for_topic(5, status, None, None, &sig)?;
            if ops < 3 {
                store.create_task(
                    &format!("Concurrent created {ops}"),
                    None,
                    "concurrent",
                    &sig,
                    false,
                )?;
            }
            ops += 1;
            if ops >= 12 {
                break;
            }
        }
        Ok(ops)
    });

    // Thread B: run `tasks cleanup --apply` concurrently with merges and metadata updates.
    let stop_cleanup = Arc::clone(&stop);
    let barrier_cleanup = Arc::clone(&start_barrier);
    let repo_cleanup = repo.clone();
    let home_cleanup = home.clone();
    let cleanup_handle = std::thread::spawn(move || -> Result<(), String> {
        let env = clean_env(&home_cleanup);
        let opened = open_fail_closed(&repo_cleanup, &env, &OpenHooks::default())?;
        let sig = test_sig_env();
        barrier_cleanup.wait();
        let mut runs = 0usize;
        while !stop_cleanup.load(Ordering::Relaxed) || runs == 0 {
            let mut out = Vec::new();
            apply_cleanup(
                &repo_cleanup,
                &opened,
                &env,
                "CON",
                "task/",
                Some(6),
                &sig,
                &mut out,
                Presentation::default(),
            )?;
            runs += 1;
            if runs >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    });

    // Threads 1..=4: merge tasks 1..=4 concurrently.
    let mut merge_handles = Vec::new();
    for i in 1..=4usize {
        let barrier = Arc::clone(&start_barrier);
        let repo_w = repo.clone();
        let home_w = home.clone();
        merge_handles.push(std::thread::spawn(move || -> Result<(), String> {
            let env = clean_env(&home_w);
            let opened = open_fail_closed(&repo_w, &env, &OpenHooks::default())?;
            let mut store = TaskStore::open(&opened, &env)?;
            let sig = test_sig_env();
            let mut out = Vec::new();
            barrier.wait();
            merge_task(&opened, &env, &mut store, i, None, &sig, &mut out)
        }));
    }

    for (idx, handle) in merge_handles.into_iter().enumerate() {
        handle
            .join()
            .unwrap()
            .unwrap_or_else(|e| panic!("concurrent merge for task {} failed: {e}", idx + 1));
    }
    stop.store(true, Ordering::Relaxed);

    let meta_ops = meta_handle
        .join()
        .unwrap()
        .expect("concurrent metadata commits/creates must not fail with refs/heads/tasks.lock");
    assert!(
        meta_ops >= 4,
        "expected at least 4 metadata ops, got {meta_ops}"
    );
    cleanup_handle
        .join()
        .unwrap()
        .expect("concurrent cleanup --apply must not fail or deadlock");

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    for i in 1..=4 {
        assert_eq!(store.read(i).unwrap().status, "merged");
        assert_eq!(
            fs::read_to_string(repo.join(format!("con-{i}.txt"))).unwrap(),
            format!("from task {i}\n")
        );
    }
    run_git(&repo, &["fsck", "--strict"]);
}

/// `[includeIf "onbranch:<dest>"]` `core.attributesFile` with `merge=union`
/// resolves overlapping edits cleanly during `build_merge_commit`.
#[test]
fn build_merge_commit_honors_onbranch_merge_union_attribute() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join("notes.txt"), "header\n").unwrap();
    run_git(&repo, &["add", "notes.txt"]);
    run_git(&repo, &["commit", "-m", "base notes"]);
    run_git(&repo, &["branch", "topic/union", "main"]);

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Union attr merge",
            "--topic",
            "topic/union",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(&repo, &tmp, "wt-union-task", "task/mrg-1", "topic/union");
    fs::write(wt_task.join("notes.txt"), "header\ntask-line\n").unwrap();
    run_git(&wt_task, &["add", "notes.txt"]);
    run_git(&wt_task, &["commit", "-m", "task notes"]);

    let wt_adv = tmp.path().join("wt-union-adv");
    run_git(
        &repo,
        &["worktree", "add", wt_adv.to_str().unwrap(), "topic/union"],
    );
    fs::write(wt_adv.join("notes.txt"), "header\ndest-line\n").unwrap();
    run_git(&wt_adv, &["add", "notes.txt"]);
    run_git(&wt_adv, &["commit", "-m", "dest notes"]);
    run_git(&repo, &["worktree", "remove", wt_adv.to_str().unwrap()]);

    let attrs_file = home.join("union.gitattributes");
    fs::write(&attrs_file, "notes.txt merge=union\n").unwrap();
    let inc_file = home.join("union.gitconfig");
    fs::write(
        &inc_file,
        format!("[core]\n\tattributesFile = {}\n", attrs_file.display()),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.onbranch:topic/union.path",
            inc_file.to_str().unwrap(),
        ],
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out}\nerr={err}");
    let merged = run_git(&repo, &["show", "topic/union:notes.txt"]);
    assert!(
        merged.contains("dest-line") && merged.contains("task-line"),
        "expected union merge result, got:\n{merged}"
    );
}

/// External merge driver configured via `[includeIf "onbranch:<dest>"]`
/// (`merge.<name>.driver` + `core.attributesFile`) is refused fail-closed and
/// never executed.
#[test]
fn build_merge_commit_refuses_onbranch_external_merge_driver() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join("shared.txt"), "base\n").unwrap();
    run_git(&repo, &["add", "shared.txt"]);
    run_git(&repo, &["commit", "-m", "base shared"]);
    run_git(&repo, &["branch", "topic/extmerge", "main"]);

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "External merge driver guard",
            "--topic",
            "topic/extmerge",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(&repo, &tmp, "wt-extm-task", "task/mrg-1", "topic/extmerge");
    fs::write(wt_task.join("shared.txt"), "task-change\n").unwrap();
    run_git(&wt_task, &["add", "shared.txt"]);
    run_git(&wt_task, &["commit", "-m", "task change"]);

    let wt_adv = tmp.path().join("wt-extm-adv");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            wt_adv.to_str().unwrap(),
            "topic/extmerge",
        ],
    );
    fs::write(wt_adv.join("shared.txt"), "dest-change\n").unwrap();
    run_git(&wt_adv, &["add", "shared.txt"]);
    run_git(&wt_adv, &["commit", "-m", "dest change"]);
    run_git(&repo, &["worktree", "remove", wt_adv.to_str().unwrap()]);

    let marker = home.join("ext-merge-driver-ran");
    let attrs_file = home.join("extmerge.gitattributes");
    fs::write(&attrs_file, "shared.txt merge=customdrv\n").unwrap();
    let inc_file = home.join("extmerge.gitconfig");
    fs::write(
        &inc_file,
        format!(
            "[core]\n\tattributesFile = {}\n[merge \"customdrv\"]\n\tdriver = touch '{}'\n",
            attrs_file.display(),
            marker.display()
        ),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.onbranch:topic/extmerge.path",
            inc_file.to_str().unwrap(),
        ],
    );

    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1, "external merge driver must be refused");
    assert!(
        err.contains("requires external merge driver 'customdrv'"),
        "expected external merge driver refusal, got:\n{err}"
    );
    assert!(
        !marker.exists(),
        "external merge driver command must never execute"
    );
}

/// External `merge.default` configured in destination `config.worktree` is
/// refused fail-closed and never executed.
#[test]
fn build_merge_commit_refuses_worktree_external_merge_default_driver() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["config", "extensions.worktreeConfig", "true"]);
    fs::write(repo.join("conflict.txt"), "base\n").unwrap();
    run_git(&repo, &["add", "conflict.txt"]);
    run_git(&repo, &["commit", "-m", "base conflict"]);

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &["create", "Worktree merge.default guard", "--body", "b"],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(&repo, &tmp, "wt-mdef-task", "task/mrg-1", "main");
    fs::write(wt_task.join("conflict.txt"), "task\n").unwrap();
    run_git(&wt_task, &["add", "conflict.txt"]);
    run_git(&wt_task, &["commit", "-m", "task conflict"]);

    fs::write(repo.join("conflict.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "conflict.txt"]);
    run_git(&repo, &["commit", "-m", "main conflict"]);

    let marker = home.join("wt-merge-default-ran");
    run_git(&repo, &["config", "--worktree", "merge.default", "wtdrv"]);
    run_git(
        &repo,
        &[
            "config",
            "--worktree",
            "merge.wtdrv.driver",
            &format!("touch '{}'", marker.display()),
        ],
    );

    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(
        code, 1,
        "external merge.default in destination config.worktree must be refused"
    );
    assert!(
        err.contains("requires external merge driver 'wtdrv'"),
        "expected external merge.default refusal, got:\n{err}"
    );
    assert!(
        !marker.exists(),
        "external merge.default driver command must never execute"
    );
}

/// External `filter.*` configured in destination `config.worktree` is refused
/// fail-closed and never executed.
#[test]
fn build_merge_commit_refuses_worktree_external_filter() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["config", "extensions.worktreeConfig", "true"]);

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &["create", "Worktree filter guard", "--body", "b"],
    );
    assert_eq!(code, 0, "{err}");

    // Only the task branch introduces `task.dat`, so detached worktree
    // creation succeeds and `merge_clean_into_index` on `int_open` must
    // refuse the external filter from destination `config.worktree`.
    let wt_task = add_task_worktree(&repo, &tmp, "wt-flt-task", "task/mrg-1", "main");
    fs::write(wt_task.join("task.dat"), "task-data\n").unwrap();
    run_git(&wt_task, &["add", "task.dat"]);
    run_git(&wt_task, &["commit", "-m", "add task.dat"]);

    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "main diverge"]);

    let marker = home.join("ext-filter-ran");
    let attrs_file = home.join("extfilter.gitattributes");
    fs::write(&attrs_file, "*.dat filter=extflt\n").unwrap();
    run_git(
        &repo,
        &[
            "config",
            "--worktree",
            "core.attributesFile",
            attrs_file.to_str().unwrap(),
        ],
    );
    run_git(
        &repo,
        &[
            "config",
            "--worktree",
            "filter.extflt.smudge",
            &format!("touch '{}'; cat", marker.display()),
        ],
    );

    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(
        code, 1,
        "external filter in destination config.worktree must be refused"
    );
    assert!(
        err.contains("requires external filter 'extflt'"),
        "expected external filter refusal, got:\n{err}"
    );
    assert!(
        !marker.exists(),
        "external filter command must never execute"
    );
}

/// `[includeIf "onbranch:<dest>"]` `core.autocrlf = true` + `core.safecrlf = true`
/// applies consistently across integration worktree materialization, 3-way
/// merge, pre-merge hook inspection, and temporary checkout cleanup.
#[test]
fn build_merge_commit_honors_onbranch_autocrlf_and_safecrlf() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(
        repo.join("shared.txt"),
        "line1\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    run_git(&repo, &["add", "shared.txt"]);
    run_git(&repo, &["commit", "-m", "base shared"]);
    run_git(&repo, &["branch", "topic/crlf", "main"]);

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Onbranch autocrlf",
            "--topic",
            "topic/crlf",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(&repo, &tmp, "wt-crlf-task", "task/mrg-1", "topic/crlf");
    fs::write(
        wt_task.join("shared.txt"),
        "line1\nline2\nline3\nline4\ntask-line5\n",
    )
    .unwrap();
    run_git(&wt_task, &["add", "shared.txt"]);
    run_git(&wt_task, &["commit", "-m", "task edit"]);

    let wt_adv = tmp.path().join("wt-crlf-adv");
    run_git(
        &repo,
        &["worktree", "add", wt_adv.to_str().unwrap(), "topic/crlf"],
    );
    fs::write(
        wt_adv.join("shared.txt"),
        "dest-line1\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    run_git(&wt_adv, &["add", "shared.txt"]);
    run_git(&wt_adv, &["commit", "-m", "dest edit"]);
    run_git(&repo, &["worktree", "remove", wt_adv.to_str().unwrap()]);

    let hooks_dir = home.join("crlf-hooks");
    let saw_crlf = home.join("saw-crlf.txt");
    write_hook(
        &hooks_dir,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\nset -e\nif grep -q '\r' shared.txt; then echo yes > '{}'; else echo no > '{}'; fi\n",
            saw_crlf.display(),
            saw_crlf.display()
        ),
    );
    let inc_file = home.join("crlf.gitconfig");
    fs::write(
        &inc_file,
        format!(
            "[core]\n\tautocrlf = true\n\tsafecrlf = true\n\thooksPath = {}\n",
            hooks_dir.display()
        ),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.onbranch:topic/crlf.path",
            inc_file.to_str().unwrap(),
        ],
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(
        !err.contains("Kept temporary merge checkout"),
        "temporary integration worktree must be removed cleanly under onbranch autocrlf:\n{err}"
    );
    assert_eq!(
        fs::read_to_string(&saw_crlf).unwrap().trim(),
        "yes",
        "pre-merge-commit should observe CRLF-smudged shared.txt in the integration worktree"
    );
    assert_eq!(
        run_git(&repo, &["show", "topic/crlf:shared.txt"]),
        "dest-line1\nline2\nline3\nline4\ntask-line5\n"
    );
}

/// Destination `[includeIf "onbranch:<dest>"]` rules are honored during
/// `build_merge_commit` and scratch removal, while a scratch-only
/// `[includeIf "gitdir:worktrees/tasks-integrate-*/"]` pointing to non-regular
/// auxiliary config files does not block the merge or retain the scratch
/// checkout.
#[test]
fn build_merge_commit_honors_destination_include_and_ignores_scratch_only_auxiliary_config() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join("notes.txt"), "header\n").unwrap();
    run_git(&repo, &["add", "notes.txt"]);
    run_git(&repo, &["commit", "-m", "base notes"]);
    run_git(&repo, &["branch", "topic/dest-vs-scratch", "main"]);

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Dest vs scratch include",
            "--topic",
            "topic/dest-vs-scratch",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(
        &repo,
        &tmp,
        "wt-dvs-task",
        "task/mrg-1",
        "topic/dest-vs-scratch",
    );
    fs::write(wt_task.join("notes.txt"), "header\ntask-line\n").unwrap();
    run_git(&wt_task, &["add", "notes.txt"]);
    run_git(&wt_task, &["commit", "-m", "task notes"]);

    let wt_adv = tmp.path().join("wt-dvs-adv");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            wt_adv.to_str().unwrap(),
            "topic/dest-vs-scratch",
        ],
    );
    fs::write(wt_adv.join("notes.txt"), "header\ndest-line\n").unwrap();
    run_git(&wt_adv, &["add", "notes.txt"]);
    run_git(&wt_adv, &["commit", "-m", "dest notes"]);
    run_git(&repo, &["worktree", "remove", wt_adv.to_str().unwrap()]);

    let dest_attrs = home.join("dest-union.gitattributes");
    fs::write(&dest_attrs, "notes.txt merge=union\n").unwrap();
    let dest_hooks = home.join("dest-hooks");
    let dest_hook_ran = home.join("dest-hook-ran");
    write_hook(
        &dest_hooks,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\nset -e\necho ok > '{}'\n",
            dest_hook_ran.display()
        ),
    );
    let dest_inc = home.join("dest.gitconfig");
    fs::write(
        &dest_inc,
        format!(
            "[core]\n\tattributesFile = {}\n\thooksPath = {}\n",
            dest_attrs.display(),
            dest_hooks.display()
        ),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.onbranch:topic/dest-vs-scratch.path",
            dest_inc.to_str().unwrap(),
        ],
    );

    let scratch_attrs_fifo = home.join("scratch-attrs.fifo");
    let scratch_excludes_fifo = home.join("scratch-excludes.fifo");
    make_fifo(&scratch_attrs_fifo);
    make_fifo(&scratch_excludes_fifo);
    let scratch_hooks = home.join("scratch-hooks");
    let scratch_hook_ran = home.join("scratch-hook-ran");
    write_hook(
        &scratch_hooks,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\nset -e\necho bad > '{}'\n",
            scratch_hook_ran.display()
        ),
    );
    let scratch_inc = home.join("scratch.gitconfig");
    fs::write(
        &scratch_inc,
        format!(
            "[core]\n\tattributesFile = {}\n\texcludesFile = {}\n\thooksPath = {}\n",
            scratch_attrs_fifo.display(),
            scratch_excludes_fifo.display(),
            scratch_hooks.display()
        ),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.gitdir:worktrees/tasks-integrate-*/.path",
            scratch_inc.to_str().unwrap(),
        ],
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(
        !err.contains("Kept temporary merge checkout"),
        "scratch-only auxiliary config must not block scratch cleanup:\n{err}"
    );
    let merged = run_git(&repo, &["show", "topic/dest-vs-scratch:notes.txt"]);
    assert!(
        merged.contains("dest-line") && merged.contains("task-line"),
        "expected destination union merge result, got:\n{merged}"
    );
    assert!(
        dest_hook_ran.exists(),
        "expected destination pre-merge-commit hook to run"
    );
    assert!(
        !scratch_hook_ran.exists(),
        "scratch-only pre-merge-commit hook must never run"
    );
    let wt_list = run_git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(
        !wt_list.contains("tasks-integrate-"),
        "temporary integration worktree must be removed:\n{wt_list}"
    );
}

/// Checked-out destination worktree gitdir include rules are honored while a
/// scratch-only gitdir include pointing to non-regular auxiliary config does
/// not block the merge or its cleanup.
#[test]
fn build_merge_commit_honors_checked_out_dest_include_over_scratch_only_include() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join("notes.txt"), "header\n").unwrap();
    run_git(&repo, &["add", "notes.txt"]);
    run_git(&repo, &["commit", "-m", "base notes"]);
    run_git(&repo, &["branch", "topic/wt-dest", "main"]);

    let wt_dest = tmp.path().join("wt-dest");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            wt_dest.to_str().unwrap(),
            "topic/wt-dest",
        ],
    );

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Checked-out dest vs scratch include",
            "--topic",
            "topic/wt-dest",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(&repo, &tmp, "wt-task", "task/mrg-1", "topic/wt-dest");
    fs::write(wt_task.join("notes.txt"), "header\ntask-line\n").unwrap();
    run_git(&wt_task, &["add", "notes.txt"]);
    run_git(&wt_task, &["commit", "-m", "task notes"]);

    fs::write(wt_dest.join("notes.txt"), "header\ndest-line\n").unwrap();
    run_git(&wt_dest, &["add", "notes.txt"]);
    run_git(&wt_dest, &["commit", "-m", "dest notes"]);

    let dest_attrs = home.join("wt-dest-union.gitattributes");
    fs::write(&dest_attrs, "notes.txt merge=union\n").unwrap();
    let dest_inc = home.join("wt-dest.gitconfig");
    fs::write(
        &dest_inc,
        format!("[core]\n\tattributesFile = {}\n", dest_attrs.display()),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.gitdir:worktrees/wt-dest/.path",
            dest_inc.to_str().unwrap(),
        ],
    );

    let scratch_attrs_fifo = home.join("scratch-wt-attrs.fifo");
    make_fifo(&scratch_attrs_fifo);
    let scratch_inc = home.join("scratch-wt.gitconfig");
    fs::write(
        &scratch_inc,
        format!(
            "[core]\n\tattributesFile = {}\n",
            scratch_attrs_fifo.display()
        ),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.gitdir:worktrees/tasks-integrate-*/.path",
            scratch_inc.to_str().unwrap(),
        ],
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(
        !err.contains("Kept temporary merge checkout"),
        "scratch-only auxiliary config must not block scratch cleanup:\n{err}"
    );
    let merged = fs::read_to_string(wt_dest.join("notes.txt")).unwrap();
    assert!(
        merged.contains("dest-line") && merged.contains("task-line"),
        "expected destination worktree to receive union-merged notes.txt, got:\n{merged}"
    );
    let wt_list = run_git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(
        !wt_list.contains("tasks-integrate-"),
        "temporary integration worktree must be removed:\n{wt_list}"
    );
}

#[test]
fn merge_refuses_untracked_files_in_source_and_destination_under_show_untracked_files_no() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRU");
    run_git(&repo, &["config", "status.showUntrackedFiles", "no"]);

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Merge untracked", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-mru-1", "task/mru-1", "main");
    fs::write(wt.join("feat.txt"), "feature\n").unwrap();
    run_git(&wt, &["add", "feat.txt"]);
    run_git(&wt, &["commit", "-m", "feat"]);

    let main_before = run_git(&repo, &["rev-parse", "main"]);
    let task_branch_before = run_git(&repo, &["rev-parse", "task/mru-1"]);

    // 1. Untracked file in source task checkout must block merge.
    let src_untracked = wt.join("wip.txt");
    fs::write(&src_untracked, "source wip\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1, "expected source untracked file to block merge");
    assert!(
        err.contains("worktree is dirty"),
        "expected dirty worktree refusal for source untracked file, got: {err}"
    );
    assert_eq!(run_git(&repo, &["rev-parse", "main"]), main_before);
    assert_eq!(
        run_git(&repo, &["rev-parse", "task/mru-1"]),
        task_branch_before
    );
    assert_eq!(fs::read_to_string(&src_untracked).unwrap(), "source wip\n");
    fs::remove_file(&src_untracked).unwrap();

    // 2. Untracked file in destination checkout must block merge.
    let dest_untracked = repo.join("dest-wip.txt");
    fs::write(&dest_untracked, "dest wip\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(
        code, 1,
        "expected destination untracked file to block merge"
    );
    assert!(
        err.contains("worktree is dirty") && err.contains("dest-wip.txt"),
        "expected dirty destination refusal for untracked file, got: {err}"
    );
    assert_eq!(run_git(&repo, &["rev-parse", "main"]), main_before);
    assert_eq!(
        run_git(&repo, &["rev-parse", "task/mru-1"]),
        task_branch_before
    );
    assert_eq!(fs::read_to_string(&dest_untracked).unwrap(), "dest wip\n");
}

#[test]
fn merge_formats_human_paths_and_keeps_absolute_path_in_saved_conflict_reason() {
    let tmp = TempDir::new().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let home = base.join("home");
    let repo = home.join("project");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("conflict.txt"), "base\n").unwrap();
    run_git(&repo, &["add", "conflict.txt"]);
    run_git(&repo, &["commit", "-m", "initial"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, "MRG", Some("main"), &test_sig_env(), true).unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Conflict task", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Dirty kept task", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let wt_dir = repo.join(".agent-worktrees");
    fs::create_dir_all(&wt_dir).unwrap();
    let exclude_path = repo.join(".git/info/exclude");
    let mut exclude = fs::read_to_string(&exclude_path).unwrap_or_default();
    exclude.push_str(".agent-worktrees/\n");
    fs::write(&exclude_path, exclude).unwrap();

    // 1. Conflicting worktree inside repo/.agent-worktrees/.
    let wt1 = wt_dir.join("mrg-1-conflict");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "task/mrg-1",
            wt1.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(wt1.join("conflict.txt"), "task side\n").unwrap();
    run_git(&wt1, &["add", "conflict.txt"]);
    run_git(&wt1, &["commit", "-m", "task edit"]);

    fs::write(repo.join("conflict.txt"), "main side\n").unwrap();
    run_git(&repo, &["add", "conflict.txt"]);
    run_git(&repo, &["commit", "-m", "main edit"]);

    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1, "expected merge conflict");
    assert!(
        err.contains(
            "In .agent-worktrees/mrg-1-conflict, merge main, resolve and commit, then retry with `tasks merge 1`."
        ),
        "expected relative path in stderr conflict instructions, got:\n{err}"
    );

    // Persisted blocked reason in claim-1.json must retain the full absolute path
    // so `tasks status` from another working directory never shows a broken cwd-relative path.
    let state_dir = repo.join(".git/tasks");
    let claim1 = read_task_session(&state_dir, 1).unwrap().unwrap();
    assert!(
        claim1
            .reason
            .contains(&format!("In {}, merge main", wt1.display())),
        "expected absolute path in persisted claim reason, got: {:?}",
        claim1.reason
    );

    // 2. Already-merged dirty worktree inside repo/.agent-worktrees/ prints relative `Kept checkout`.
    let wt2 = wt_dir.join("mrg-2-dirty");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            "-b",
            "task/mrg-2",
            wt2.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(wt2.join("untracked.txt"), "keep\n").unwrap();
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "2"]);
    assert_eq!(
        code, 0,
        "already-merged dirty checkout should succeed: {err}"
    );
    assert!(
        err.contains("Kept checkout .agent-worktrees/mrg-2-dirty: "),
        "expected relative path in Kept checkout notice, got:\n{err}"
    );
}

#[test]
fn merge_colocated_jj_detached_head_succeeds_and_prints_working_copy_hint() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, _wt) = setup_task_worktree_commit(
        &tmp,
        "Colocated jj merge",
        "wt-jj-merge",
        "jj-feat.txt",
        "merged\n",
        "feat: colocated jj change",
    );

    // Simulate a colocated Jujutsu repository: real `.jj/` directory with
    // `.jj/.gitignore` containing `/*` and detached primary `.git/HEAD`.
    let jj_dir = repo.join(".jj");
    fs::create_dir(&jj_dir).unwrap();
    fs::write(jj_dir.join(".gitignore"), "/*\n").unwrap();
    let old_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    run_git(&repo, &["checkout", "--detach", &old_main]);

    let task_tip = run_git(&repo, &["rev-parse", "task/mrg-1"])
        .trim()
        .to_owned();
    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "colocated jj merge failed:\nout={out}\nerr={err}");
    assert!(
        out.contains("MRG-1 (Colocated jj merge) merged into local main."),
        "expected merge headline, got:\n{out}"
    );
    assert!(
        out.contains("without moving the Jujutsu working copy")
            && out.contains("jj new main")
            && out.contains("jj rebase -d main"),
        "expected post-merge jj working-copy hint, got:\n{out}"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "main"]).trim(),
        task_tip,
        "refs/heads/main should advance to task tip"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "HEAD"]).trim(),
        old_main,
        "detached primary HEAD must remain untouched"
    );
    assert!(
        !repo.join("jj-feat.txt").exists(),
        "primary working copy must not be mutated"
    );
}

#[test]
fn merge_plain_git_detached_head_does_not_print_jj_hint() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, _wt) = setup_task_worktree_commit(
        &tmp,
        "Plain detached merge",
        "wt-plain-detached",
        "plain-feat.txt",
        "merged\n",
        "feat: plain detached change",
    );

    let old_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    run_git(&repo, &["checkout", "--detach", &old_main]);

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(
        code, 0,
        "plain detached merge failed:\nout={out}\nerr={err}"
    );
    assert!(
        out.contains("MRG-1 (Plain detached merge) merged into local main."),
        "expected merge headline, got:\n{out}"
    );
    assert!(
        !out.contains("Jujutsu") && !out.contains("jj new") && !out.contains("jj rebase"),
        "plain Git repo must not print jj hint, got:\n{out}"
    );
}

#[test]
fn merge_colocated_jj_checked_out_destination_does_not_print_jj_hint() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, _wt) = setup_task_worktree_commit(
        &tmp,
        "Colocated attached merge",
        "wt-jj-attached",
        "attached-feat.txt",
        "merged\n",
        "feat: colocated attached change",
    );

    let jj_dir = repo.join(".jj");
    fs::create_dir(&jj_dir).unwrap();
    fs::write(jj_dir.join(".gitignore"), "/*\n").unwrap();

    // Primary checkout remains attached to `main`, so `find_destination_checkout`
    // matches and updates the working copy directly.
    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(
        code, 0,
        "colocated attached merge failed:\nout={out}\nerr={err}"
    );
    assert!(repo.join("attached-feat.txt").exists());
    assert!(
        !out.contains("Jujutsu") && !out.contains("jj new") && !out.contains("jj rebase"),
        "checked-out destination should not print detached-working-copy jj hint, got:\n{out}"
    );
}
