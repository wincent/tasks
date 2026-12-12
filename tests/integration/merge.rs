use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::fixtures::{
    ChildGuard, add_task_worktree, clean_env, init_tasks_repo, invoke_cli as invoke, prepend_path,
    run_git, tasks_cmd, test_sig_env, wait_until, write_executable, write_hook,
};
use tasks::cli::workflow::{TaskSessionRecord, merge_task, read_task_session, write_task_session};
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
    let (code, _, err) = invoke(&repo, &home, &["create", title, "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    for &(extra_title, extra_body) in extra_tasks {
        let (code, _, err) = invoke(&repo, &home, &["create", extra_title, "--body", extra_body]);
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

#[test]
fn preflight_assume_unchanged_merge_ff_off_bogus_reserved_topic_and_messages() {
    // 1. `assume-unchanged` on task checkout is rejected and marks blocked.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Assume valid", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-av", "task/mrg-1", "main");
        fs::write(wt.join("f.txt"), "v1\n").unwrap();
        run_git(&wt, &["add", "f.txt"]);
        run_git(&wt, &["commit", "-m", "add f"]);
        run_git(&wt, &["update-index", "--assume-unchanged", "f.txt"]);

        let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("assume-unchanged") && err.contains("f.txt"),
            "expected assume-unchanged refusal, got: {err}"
        );
        assert!(err.contains("MRG-1 needs attention:"), "{err}");
        assert!(err.contains("Retry with `tasks merge 1`"), "{err}");
    }

    // 2. `merge.ff=off` forces a 3-way merge commit even when fast-forward is possible,
    //    and `merge.ff=bogus` propagates a parse error!
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "FF config", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-ff", "task/mrg-1", "main");
        fs::write(wt.join("ff.txt"), "ff\n").unwrap();
        run_git(&wt, &["add", "ff.txt"]);
        run_git(&wt, &["commit", "-m", "ff work"]);

        // First: bogus value errors and marks blocked.
        run_git(&repo, &["config", "merge.ff", "bogus"]);
        let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("merge.ff:") && err.contains("invalid boolean"),
            "expected merge.ff parse error, got: {err}"
        );

        // Second: `merge.ff=off` produces a 2-parent merge commit even though fast-forwardable!
        run_git(&repo, &["config", "merge.ff", "off"]);
        let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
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

    // 3. Reserved `Topic: TASK/other` (case-insensitive) is rejected before resolving `dest_ref`,
    //    plus aligned error messages for missing branch inference and missing recorded topic.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Reserved topic", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        // Cannot infer task from main branch:
        let (code, _, err) = invoke(&repo, &home, &["merge"]);
        assert_eq!(code, 1);
        assert_eq!(
            err.trim(),
            "tasks: cannot infer task from current branch; use `tasks merge NUMBER`"
        );

        // Commit a reserved `Topic: TASK/bad` directly onto `refs/heads/tasks`:
        let tasks_dir = repo.join("tasks");
        let task_file = tasks_dir.join("MRG-1 Reserved topic.md");
        let content = fs::read_to_string(&task_file).unwrap();
        let with_reserved = content.replace("Status: open\n", "Status: open\nTopic: TASK/bad\n");
        fs::write(&task_file, with_reserved).unwrap();
        run_git(&tasks_dir, &["add", "."]);
        run_git(&tasks_dir, &["commit", "-m", "set reserved topic"]);

        let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("reserved task/ branch namespace"),
            "expected reserved namespace error, got: {err}"
        );

        // Missing recorded topic guidance:
        let with_missing = fs::read_to_string(&task_file)
            .unwrap()
            .replace("Topic: TASK/bad\n", "Topic: topic/gone\n");
        fs::write(&task_file, with_missing).unwrap();
        run_git(&tasks_dir, &["add", "."]);
        run_git(&tasks_dir, &["commit", "-m", "set missing topic"]);
        let _wt = add_task_worktree(&repo, &tmp, "wt-m", "task/mrg-1", "main");
        let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 1);
        assert!(
            err.contains("recorded topic \"topic/gone\" is missing; restore it before continuing"),
            "expected missing topic guidance, got: {err}"
        );
    }
}

#[test]
fn dirty_tasks_preflight_before_publish_and_post_publish_metadata_error_wrapping() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(&repo, &home, &["create", "Metadata pin", "--body", "b"]);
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
    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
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
    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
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
    let (code, _, err) = invoke(&repo, &home, &["create", "Already in main", "--body", "b"]);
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

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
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
    let (code, _, err) = invoke(&repo, &home, &["create", "Crash recovery", "--body", "b"]);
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
    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(
        err.contains("unrelated staged changes"),
        "expected unrelated staged changes refusal, got: {err}"
    );
    run_git(&repo, &["rm", "-f", "unrelated.txt"]);

    // 3. Staged-only change on destination matching the exact merged tree completes crash recovery!
    fs::write(repo.join("recovered.txt"), "from task\n").unwrap();
    run_git(&repo, &["add", "recovered.txt"]);
    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "crash recovery merge failed: out={out} err={err}");
    assert!(out.contains("merged into local main."), "out={out}");
    assert_eq!(
        fs::read_to_string(repo.join("recovered.txt")).unwrap(),
        "from task\n"
    );
}

#[test]
fn mid_run_topic_change_aborts_auto_merge_and_no_change_close_uses_run_result_heading() {
    // 1. Mid-run `Topic:` change aborts auto-merge before mutating old target branch `main`!
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        run_git(&repo, &["branch", "topic/new", "main"]);
        let (code, _, err) = invoke(&repo, &home, &["create", "Mid-run topic", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
        let before_topic = run_git(&repo, &["rev-parse", "topic/new"])
            .trim()
            .to_owned();

        let mock_bin = home.join("mock-bin");
        fs::create_dir(&mock_bin).unwrap();
        let mock_pi = mock_bin.join("pi");
        let tasks_dir = repo.join("tasks");
        let task_file = tasks_dir.join("MRG-1 Mid-run topic.md");
        write_executable(
            &mock_pi,
            &format!(
                r#"#!/bin/sh
set -e
# Commit work in the task worktree (find it from .agent-worktrees)
wt=$(ls -d '{repo}/.agent-worktrees/mrg-1-'* | head -n 1)
printf 'work\n' > "$wt/work.txt"
git -C "$wt" add work.txt
git -C "$wt" -c user.name=Pi -c user.email=pi@example.com commit -m "pi work" >/dev/null
# Mutate Topic: mid-run on refs/heads/tasks
awk '{{ print; if ($0 == "Status: active") print "Topic: topic/new" }}' '{task_file}' > '{task_file}.tmp' && mv '{task_file}.tmp' '{task_file}'
git -C '{tasks_dir}' add .
git -C '{tasks_dir}' -c user.name=Pi -c user.email=pi@example.com commit -m "retarget topic" >/dev/null
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Implemented."}}]}}}}\n'
"#,
                repo = repo.display(),
                task_file = task_file.display(),
                tasks_dir = tasks_dir.display(),
            ),
        );

        let path_env = prepend_path(&mock_bin);
        let out = tasks_cmd(&repo, &home)
            .args(["run", "1"])
            .env("PATH", path_env)
            .output()
            .unwrap();
        assert!(!out.status.success(), "mid-run topic change must abort");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("topic changed during the run from \"main\" to \"topic/new\""),
            "expected mid-run topic change error, got:\n{stderr}"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "main"]).trim(),
            before_main,
            "old target branch main must NOT be mutated"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "topic/new"]).trim(),
            before_topic,
            "new target branch must NOT be mutated without review"
        );

        // Verify `chore: record active for MRG-1` was used when activating!
        let log = run_git(&repo, &["log", "--format=%s", "refs/heads/tasks"]);
        assert!(
            log.contains("chore: record active for MRG-1"),
            "expected chore: record active commit subject, got:\n{log}"
        );
    }

    // 2. No-change close from `tasks run` uses `## Run result (<TS>)` and `chore: record closed for <ID>`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "No changes", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let mock_bin = home.join("mock-bin");
        fs::create_dir(&mock_bin).unwrap();
        let mock_pi = mock_bin.join("pi");
        write_executable(
            &mock_pi,
            "#!/bin/sh\nprintf '{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Already satisfied.\"}]}}\\n'\n",
        );

        let path_env = prepend_path(&mock_bin);
        let out = tasks_cmd(&repo, &home)
            .args(["run", "1"])
            .env("PATH", path_env)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "no-change run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let subj = run_git(&repo, &["log", "-1", "--format=%s", "refs/heads/tasks"]);
        assert_eq!(subj.trim(), "chore: record closed for MRG-1");
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        let t = store.read(1).unwrap();
        assert_eq!(t.status, "closed");
        assert!(
            t.content.contains("## Run result (") && t.content.contains("Already satisfied."),
            "expected ## Run result heading on no-change close, got:\n{}",
            t.content
        );
    }
}

#[test]
fn primary_checkout_and_foreign_worktree_merge_handling() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(&repo, &home, &["create", "Primary task", "--body", "b"]);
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
    let (code, _, err) = invoke(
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
    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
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
    let (code, _, err) = invoke(&repo, &home, &["create", "Bad status", "--body", "b"]);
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
    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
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
    let (code, _, err) = invoke(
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
    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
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
        let (code, _, err) = invoke(&repo, &home, &["create", "Source intent", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-source-ita", "task/ita-1", "main");
        fs::write(wt.join("committed.txt"), "ok\n").unwrap();
        run_git(&wt, &["add", "committed.txt"]);
        run_git(&wt, &["commit", "-m", "committed work"]);

        let intent_file = wt.join("wip-intent.txt");
        fs::write(&intent_file, "do not lose me\n").unwrap();
        run_git(&wt, &["add", "-N", "wip-intent.txt"]);

        let main_before = run_git(&repo, &["rev-parse", "main"]);
        let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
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
        let (code, _, err) = invoke(&repo, &home, &["create", "Dest intent", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-dest-ita", "task/ita-1", "main");
        fs::write(wt.join("feat.txt"), "ok\n").unwrap();
        run_git(&wt, &["add", "feat.txt"]);
        run_git(&wt, &["commit", "-m", "feat"]);

        let dest_intent = repo.join("dest-intent.txt");
        fs::write(&dest_intent, "local wip on main\n").unwrap();
        run_git(&repo, &["add", "-N", "dest-intent.txt"]);

        let main_before = run_git(&repo, &["rev-parse", "main"]);
        let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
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

    let (code, _, err) = invoke(&repo, &home, &["create", "Broken nested wt", "--body", "b"]);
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
    let (code, _, err) = invoke(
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
        let (code, _, err) = invoke(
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
            if ops >= 40 {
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
            tasks::cli::workflow::apply_cleanup(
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
            if runs >= 10 {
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
