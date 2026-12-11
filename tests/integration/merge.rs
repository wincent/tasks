use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::fixtures::{
    ChildGuard, TASKS_BIN, clean_env, create_task_record, init_tasks_repo, init_tasks_repo_with,
    invoke_cli as invoke, run_git, run_tasks_piped, tasks_cmd, test_sig_env, wait_until,
    write_executable,
};
use tasks::cli::workflow::{
    TaskSessionRecord, checkout_use_lock_path, merge_task, merge_task_with_presentation_and_cwd,
    read_task_session, resolve_hooks_dir, run_hook_if_present_streaming, write_task_session,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::{
    ExpectedWorktreePaths, describe_changes, read_head, reference_exact, remove_worktree_with_cwd,
    status_and_index_audit,
};
use tasks::state::{StateLock, probe_lock_held, repo_state_dir};
use tasks::store::{TaskStore, metadata_lock_path};
use tasks::terminal::Presentation;
use tasks::transactions::{RefTransaction, commit_buffer, write_signed_commit};
use tasks::worktrees::ActorSignature;
use tempfile::TempDir;

fn add_task_worktree(repo: &Path, tmp: &TempDir, name: &str, branch: &str, base: &str) -> PathBuf {
    run_git(repo, &["branch", branch, base]);
    let wt = fs::canonicalize(tmp.path()).unwrap().join(name);
    run_git(repo, &["worktree", "add", wt.to_str().unwrap(), branch]);
    wt
}

fn write_hook(hooks_dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(hooks_dir).unwrap();
    let p = hooks_dir.join(name);
    write_executable(&p, body);
    p
}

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
fn merge_hooks_order_staging_message_editing_and_post_merge_warning() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(&repo, &home, &["create", "Hooked merge", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-hooks", "task/mrg-1", "main");
    fs::write(wt.join("task.txt"), "task\n").unwrap();
    run_git(&wt, &["add", "task.txt"]);
    run_git(&wt, &["commit", "-m", "task commit"]);

    // Diverge main so 3-way merge runs.
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "main commit"]);

    let trace_file = home.join("hook-trace.log");
    let hooks_dir = home.join("hooks");
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );

    write_hook(
        &hooks_dir,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\necho pre-merge-stdout\necho pre-merge-stderr >&2\necho pre-merge >> '{}'\nprintf 'from-hook\\n' > hook-staged.txt\ngit add hook-staged.txt\n",
            trace_file.display()
        ),
    );
    write_hook(
        &hooks_dir,
        "prepare-commit-msg",
        &format!(
            "#!/bin/sh\necho \"prepare:$2:$(cat \"$1\")\" >> '{}'\nprintf 'Edited-By: prepare-commit-msg\\n' >> \"$1\"\n",
            trace_file.display()
        ),
    );
    write_hook(
        &hooks_dir,
        "commit-msg",
        &format!(
            "#!/bin/sh\necho commit-msg >> '{}'\nprintf 'Checked-By: commit-msg\\n' >> \"$1\"\n",
            trace_file.display()
        ),
    );
    write_hook(
        &hooks_dir,
        "post-merge",
        &format!(
            "#!/bin/sh\necho \"post-merge-arg:$1\" >> '{}'\necho post-merge-stdout-line\necho post-merge-stderr-line >&2\nexit 9\n",
            trace_file.display()
        ),
    );

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(
        code, 0,
        "post-merge failure must still exit 0; out={out} err={err}"
    );
    assert!(
        out.contains("MRG-1 (Hooked merge) merged into local main."),
        "expected success headline on stdout, got: {out}"
    );
    assert!(
        err.contains("pre-merge-stdout") && err.contains("pre-merge-stderr"),
        "pre-merge-commit stdout/stderr must stream to stderr: {err}"
    );
    assert!(
        err.contains("post-merge-stdout-line") && err.contains("post-merge-stderr-line"),
        "post-merge stdout/stderr must stream to stderr: {err}"
    );
    assert!(
        err.contains("Local main was updated, but post-merge failed:"),
        "expected post-merge warning on stderr, got: {err}"
    );

    let trace = fs::read_to_string(&trace_file).unwrap();
    assert!(
        trace.contains(
            "pre-merge\nprepare:merge:Merge MRG-1: Hooked merge\ncommit-msg\npost-merge-arg:0\n"
        ),
        "unexpected hook trace:\n{trace}"
    );

    // Verify hook-staged file and edited commit message landed in the merge commit!
    assert_eq!(
        fs::read_to_string(repo.join("hook-staged.txt")).unwrap(),
        "from-hook\n"
    );
    let merge_msg = run_git(&repo, &["log", "-1", "--format=%B", "main"]);
    assert!(
        merge_msg.contains("Merge MRG-1: Hooked merge"),
        "{merge_msg}"
    );
    assert!(
        merge_msg.contains("Edited-By: prepare-commit-msg"),
        "{merge_msg}"
    );
    assert!(merge_msg.contains("Checked-By: commit-msg"), "{merge_msg}");

    // Verify metadata commit subject and NO extra `## Merged` note body!
    let tasks_subject = run_git(&repo, &["log", "-1", "--format=%s", "refs/heads/tasks"]);
    assert_eq!(tasks_subject.trim(), "chore: record merged for MRG-1");
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let t = store.read(1).unwrap();
    assert_eq!(t.status, "merged");
    assert!(
        !t.content.contains("## Merged"),
        "merge must not append extra ## Merged note body: {}",
        t.content
    );
}

#[test]
fn merge_commit_msg_hook_only_still_rebuilds_index_tree() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(
        &repo,
        &home,
        &["create", "Commit-msg hook index edit", "--body", "Details"],
    );
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-commit-msg", "task/mrg-1", "main");
    fs::write(wt.join("task.txt"), "task\n").unwrap();
    run_git(&wt, &["add", "task.txt"]);
    run_git(&wt, &["commit", "-m", "task commit"]);

    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "main commit"]);

    let hooks_dir = home.join("hooks-commit-msg-only");
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    write_hook(
        &hooks_dir,
        "commit-msg",
        "#!/bin/sh\nprintf 'from-commit-msg\\n' > commit-msg-staged.txt\ngit add commit-msg-staged.txt\n",
    );

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out} err={err}");
    assert_eq!(
        fs::read_to_string(repo.join("commit-msg-staged.txt")).unwrap(),
        "from-commit-msg\n"
    );
}

#[test]
fn merge_hooks_abort_on_nonzero_and_reject_symlink_merge_msg() {
    // 1. Non-zero `pre-merge-commit` and `commit-msg` abort merge and mark task blocked.
    for failing_hook in ["pre-merge-commit", "commit-msg"] {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Abort hook", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-abort", "task/mrg-1", "main");
        fs::write(wt.join("t.txt"), "t\n").unwrap();
        run_git(&wt, &["add", "t.txt"]);
        run_git(&wt, &["commit", "-m", "t"]);
        fs::write(repo.join("m.txt"), "m\n").unwrap();
        run_git(&repo, &["add", "m.txt"]);
        run_git(&repo, &["commit", "-m", "m"]);

        let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
        let hooks_dir = home.join("hooks");
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
        );
        write_hook(
            &hooks_dir,
            failing_hook,
            "#!/bin/sh\necho hook-rejected >&2\nexit 1\n",
        );

        let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 1);
        assert!(err.contains("hook-rejected"), "{err}");
        assert!(err.contains("MRG-1 needs attention:"), "{err}");
        assert!(err.contains("Retry with `tasks merge 1`"), "{err}");
        assert_eq!(
            run_git(&repo, &["rev-parse", "main"]).trim(),
            before_main,
            "main must not move when {failing_hook} aborts"
        );
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.read(1).unwrap().status, "blocked");
        let rec = read_task_session(&repo_state_dir(&opened.common_dir), 1)
            .unwrap()
            .expect("claim-1.json should be created on merge failure");
        assert!(!rec.reason.is_empty());
    }

    // 2. Non-regular `MERGE_MSG` (symlink replaced by `prepare-commit-msg`) is rejected fail-closed.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Symlink msg", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-sym", "task/mrg-1", "main");
        fs::write(wt.join("t.txt"), "t\n").unwrap();
        run_git(&wt, &["add", "t.txt"]);
        run_git(&wt, &["commit", "-m", "t"]);
        fs::write(repo.join("m.txt"), "m\n").unwrap();
        run_git(&repo, &["add", "m.txt"]);
        run_git(&repo, &["commit", "-m", "m"]);

        let secret = home.join("secret.txt");
        fs::write(&secret, "TOP_SECRET_SENTINEL\n").unwrap();
        let hooks_dir = home.join("hooks");
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
        );
        write_hook(
            &hooks_dir,
            "prepare-commit-msg",
            &format!(
                "#!/bin/sh\nrm -f \"$1\"\nln -s '{}' \"$1\"\n",
                secret.display()
            ),
        );
        let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 1);
        assert!(!err.contains("TOP_SECRET_SENTINEL"), "{err}");
    }
}

#[test]
fn post_merge_hook_skipped_when_dest_unchecked_out_or_already_ancestor() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["branch", "topic/unchecked", "main"]);
    let (code, _, err) = invoke(
        &repo,
        &home,
        &[
            "create",
            "Unchecked topic",
            "--topic",
            "topic/unchecked",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let wt = add_task_worktree(&repo, &tmp, "wt-u", "task/mrg-1", "topic/unchecked");
    fs::write(wt.join("u.txt"), "u\n").unwrap();
    run_git(&wt, &["add", "u.txt"]);
    run_git(&wt, &["commit", "-m", "u"]);

    let marker = home.join("post-merge-ran");
    let hooks_dir = home.join("hooks");
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    write_hook(
        &hooks_dir,
        "post-merge",
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    );

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out} err={err}");
    assert!(
        !marker.exists(),
        "post-merge must NOT fall back to caller worktree when destination is unchecked-out"
    );

    // Now rerun `tasks merge 2` on already-merged main task (checked out in repo):
    let (code, _, err) = invoke(&repo, &home, &["create", "Already merged", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let _wt2 = add_task_worktree(&repo, &tmp, "wt-a", "task/mrg-2", "main");
    let (code, _, err) = invoke(&repo, &home, &["merge", "2"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !marker.exists(),
        "post-merge must NOT run when task is already an ancestor"
    );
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

        let path_env = format!(
            "{}:{}",
            mock_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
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

        let path_env = format!(
            "{}:{}",
            mock_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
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
fn three_way_merge_hook_untracked_file_blocks_publication_and_keeps_scratch_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(&repo, &home, &["create", "Stray hook file", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-stray", "task/mrg-1", "main");
    fs::write(wt.join("task.txt"), "task\n").unwrap();
    run_git(&wt, &["add", "task.txt"]);
    run_git(&wt, &["commit", "-m", "task commit"]);

    // Diverge `main` so a 3-way merge runs in a scratch checkout.
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "main commit"]);

    let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    let hooks_dir = home.join("hooks");
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    write_hook(
        &hooks_dir,
        "pre-merge-commit",
        "#!/bin/sh\nprintf 'hook-stray\\n' > stray.txt\nexit 0\n",
    );

    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(
        code, 1,
        "hook-created untracked file must block merge: {err}"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "main"]).trim(),
        before_main,
        "main must remain untouched when scratch worktree is dirty"
    );
    assert!(
        err.contains("worktree is dirty:"),
        "expected dirty worktree error on stderr, got:\n{err}"
    );
    let kept_prefix = "Kept temporary merge checkout ";
    let kept_line = err
        .lines()
        .find(|l| l.starts_with(kept_prefix))
        .unwrap_or_else(|| panic!("expected `{kept_prefix}...` notice on stderr, got:\n{err}"));
    let rest = &kept_line[kept_prefix.len()..];
    let kept_path_str = rest
        .split_once(": ")
        .map(|(p, _)| p)
        .unwrap_or_else(|| panic!("malformed kept line: {kept_line}"));
    let kept_path = std::path::Path::new(kept_path_str);
    assert!(
        kept_path.exists(),
        "temporary merge checkout must be preserved at {}",
        kept_path.display()
    );
    assert_eq!(
        fs::read_to_string(kept_path.join("stray.txt")).unwrap(),
        "hook-stray\n"
    );

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    assert_eq!(store.read(1).unwrap().status, "blocked");

    // Clean up preserved temporary integration checkout so test leaves no debris in temp_dir.
    if let Some(parent) = kept_path.parent() {
        let _ = fs::remove_dir_all(parent);
    }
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
fn merge_hooks_scrub_ambient_git_env_vars() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(
        &repo,
        &home,
        &["create", "Ambient env merge", "--body", "b"],
    );
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-ambient", "task/mrg-1", "main");
    fs::write(wt.join("task.txt"), "task\n").unwrap();
    run_git(&wt, &["add", "task.txt"]);
    run_git(&wt, &["commit", "-m", "task commit"]);

    // Diverge main so 3-way merge runs `pre-merge-commit`, `prepare-commit-msg`,
    // `commit-msg`, and `post-merge`.
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "main commit"]);

    let post_merge_toplevel = home.join("post-merge-toplevel.txt");
    let hooks_dir = home.join("hooks-ambient");
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );

    let env_check = r#"for v in GIT_DIR GIT_WORK_TREE GIT_COMMON_DIR GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES; do
  if eval '[ -n "${'"$v"'+x}" ]'; then
    echo "leaked $v" >&2
    exit 1
  fi
done
"#;

    write_hook(
        &hooks_dir,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\nset -e\n{env_check}printf 'from-hook\\n' > hook-staged.txt\ngit add hook-staged.txt\n"
        ),
    );
    write_hook(
        &hooks_dir,
        "post-merge",
        &format!(
            "#!/bin/sh\nset -e\n{env_check}git rev-parse --show-toplevel > '{}'\n",
            post_merge_toplevel.display()
        ),
    );

    let out = tasks_cmd(&repo, &home)
        .env("GIT_DIR", "/nonexistent-git-dir")
        .env("GIT_WORK_TREE", "/nonexistent-work-tree")
        .env("GIT_COMMON_DIR", "/nonexistent-common-dir")
        .env("GIT_INDEX_FILE", "/nonexistent-index")
        .env("GIT_OBJECT_DIRECTORY", "/nonexistent-objects")
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "/nonexistent-alt-objects",
        )
        .args(["merge", "1"])
        .output()
        .expect("spawn tasks merge");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tasks merge with ambient Git env vars failed:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        !stderr.contains("post-merge failed"),
        "post-merge must succeed with ambient Git env vars scrubbed:\nstderr={stderr}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("hook-staged.txt")).unwrap(),
        "from-hook\n"
    );
    let recorded = fs::read_to_string(&post_merge_toplevel).unwrap();
    assert_eq!(
        fs::canonicalize(recorded.trim()).unwrap(),
        fs::canonicalize(&repo).unwrap()
    );
}

#[test]
fn empty_core_hooks_path_disables_hooks() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    write_hook(
        &repo.join(".git/hooks"),
        "post-merge",
        "#!/bin/sh\nexit 1\n",
    );
    run_git(&repo, &["config", "core.hooksPath", ""]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    assert_eq!(resolve_hooks_dir(&opened, &env).unwrap(), None);
    assert!(
        !run_hook_if_present_streaming(&opened, &env, "post-merge", &["0"], &mut Vec::new())
            .unwrap()
    );
}

#[test]
fn merge_verify_signatures_refuses_unsigned_and_ff_only_case_insensitive() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(&repo, &home, &["create", "Task One", "--body", "Details"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-1", "task/mrg-1", "main");
    fs::write(wt.join("task.txt"), "work\n").unwrap();
    run_git(&wt, &["add", "task.txt"]);
    run_git(&wt, &["commit", "-m", "task work"]);
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "advance main"]);

    // 1. `merge.verifySignatures = true` refuses unsigned task tip.
    run_git(&repo, &["config", "merge.verifySignatures", "true"]);
    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(err.contains("not signed"), "got: {err}");
    run_git(&repo, &["config", "--unset", "merge.verifySignatures"]);

    // 2. `merge.ff = ONLY` (case-insensitive) refuses diverged merge.
    run_git(&repo, &["config", "merge.ff", "ONLY"]);
    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(err.contains("merge.ff=only"), "got: {err}");
}

#[test]
fn diverged_three_way_signed_merge_passes_fsck() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(
        &repo,
        &home,
        &["create", "Diverged merge", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-1", "task/mrg-1", "main");
    fs::write(wt.join("side.txt"), "from-task\n").unwrap();
    run_git(&wt, &["add", "side.txt"]);
    run_git(&wt, &["commit", "-m", "task side"]);

    // Advance main so merge must create a 3-way tree and 2-parent merge commit.
    fs::write(repo.join("main-only.txt"), "from-main\n").unwrap();
    run_git(&repo, &["add", "main-only.txt"]);
    run_git(&repo, &["commit", "-m", "main side"]);

    // Configure fake GPG signer so `merge_task` signs the 3-way merge commit.
    let fake_gpg = tmp.path().join("fake-gpg-sign.sh");
    write_executable(
        &fake_gpg,
        "#!/bin/sh\ncat >/dev/null\nprintf '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 AAAA\\n' >&2\nprintf -- '-----BEGIN PGP SIGNATURE-----\\n\\nQUJDRA==\\n-----END PGP SIGNATURE-----\\n'\n",
    );
    run_git(&repo, &["config", "commit.gpgsign", "true"]);
    run_git(
        &repo,
        &["config", "gpg.program", fake_gpg.to_str().unwrap()],
    );

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "diverged signed 3-way merge failed: {err}");
    assert!(
        out.contains("MRG-1 (Diverged merge) merged into local main."),
        "got: {out}"
    );
    assert!(repo.join("side.txt").exists());
    assert!(repo.join("main-only.txt").exists());
    let head_obj = run_git(&repo, &["cat-file", "-p", "HEAD"]);
    assert!(
        head_obj.contains("gpgsig "),
        "merge commit was not signed:\n{head_obj}"
    );
    run_git(&repo, &["fsck", "--strict"]);
}

#[test]
fn publish_merge_emits_missing_ssh_revocation_file_warning_to_stderr() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");

    let (code, _, err) = invoke(
        &repo,
        &home,
        &["create", "Signed task", "--body", "Details"],
    );
    assert_eq!(code, 0, "{err}");

    let wt_dir = add_task_worktree(&repo, &tmp, "wt-sig-1", "task/mrg-1", "main");
    fs::write(wt_dir.join("signed.txt"), "signed work\n").unwrap();
    run_git(&wt_dir, &["add", "signed.txt"]);
    run_git(&wt_dir, &["commit", "-m", "unsigned placeholder"]);

    // Replace tip of task/mrg-1 with a commit carrying SSH signature armor.
    let env = clean_env(&home);
    let signed_tip = {
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let cur_id = reference_exact(&opened, "refs/heads/task/mrg-1")
            .unwrap()
            .id
            .unwrap();
        let commit = opened.repo.find_commit(cur_id).unwrap();
        let tree_id = commit.tree_id().unwrap().detach();
        let parent_id = commit.parent_ids().next().unwrap().detach();
        let actor = ActorSignature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            unix_seconds: 1_717_245_000,
            offset_minutes: 0,
        };
        let payload = commit_buffer(
            &opened,
            tree_id,
            &[parent_id],
            &actor,
            &actor,
            "signed task commit\n",
        )
        .unwrap();
        let sig = b"-----BEGIN SSH SIGNATURE-----\n\nQUJDRA==\n-----END SSH SIGNATURE-----\n";
        write_signed_commit(&opened, &payload, sig).unwrap()
    };
    run_git(&wt_dir, &["reset", "--hard", &signed_tip.to_string()]);

    let allowed = tmp.path().join("allowed_signers");
    fs::write(&allowed, "alice@example.invalid ssh-ed25519 AAAA\n").unwrap();
    let fake_ssh = tmp.path().join("fake-ssh-verify.sh");
    write_executable(
        &fake_ssh,
        r#"#!/bin/sh
if [ "$2" = "find-principals" ]; then
    echo 'alice@example.invalid'
    exit 0
fi
cat >/dev/null
echo 'Good "git" signature for alice@example.invalid with ED25519 key SHA256:abc'
"#,
    );

    let missing_revocation = tmp.path().join("missing_revocations");
    run_git(&repo, &["config", "merge.verifySignatures", "true"]);
    run_git(&repo, &["config", "gpg.format", "ssh"]);
    run_git(
        &repo,
        &["config", "gpg.ssh.program", fake_ssh.to_str().unwrap()],
    );
    run_git(
        &repo,
        &[
            "config",
            "gpg.ssh.allowedSignersFile",
            allowed.to_str().unwrap(),
        ],
    );
    run_git(
        &repo,
        &[
            "config",
            "gpg.ssh.revocationFile",
            missing_revocation.to_str().unwrap(),
        ],
    );

    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "merge failed: {err}");
    assert!(
        err.contains("warning: ssh signing revocation file configured but not found:"),
        "expected missing SSH revocation file warning on stderr, got: {err:?}"
    );
    assert!(
        err.contains("missing_revocations"),
        "expected configured revocation path in stderr warning, got: {err:?}"
    );
}

#[test]
fn merge_task_syncs_linked_and_primary_destination_worktrees_and_preflights_before_publish() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo_with(&tmp, "T", Some("main"), true).0;
    let env = clean_env(tmp.path());

    // 1. Linked destination worktree (`topic/feat`) synced when merging from primary (`main`).
    run_git(&repo_dir, &["branch", "topic/feat", "main"]);
    let wt_topic = tmp.path().join("wt-topic");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_topic.to_str().unwrap(), "topic/feat"],
    );

    create_task_record(&repo_dir, &env, "T", 1, "Feature work", Some("topic/feat"));
    run_git(&repo_dir, &["branch", "task/t-1", "topic/feat"]);
    let wt_t1 = tmp.path().join("wt-t1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t1.to_str().unwrap(), "task/t-1"],
    );
    fs::write(wt_t1.join("feat.txt"), "feature content\n").unwrap();
    run_git(&wt_t1, &["add", "feat.txt"]);
    run_git(&wt_t1, &["commit", "-m", "add feat"]);

    // 1a. Dirty linked destination worktree MUST refuse BEFORE publishing `refs/heads/topic/feat`!
    fs::write(wt_topic.join("README.md"), "dirty local edit\n").unwrap();
    let before_tip = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        reference_exact(&opened, "refs/heads/topic/feat")
            .unwrap()
            .id
            .unwrap()
    };
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        let err = merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap_err();
        assert!(err.contains("dirty"), "expected dirty error, got: {err}");
    }
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let after_tip = reference_exact(&opened, "refs/heads/topic/feat")
            .unwrap()
            .id
            .unwrap();
        assert_eq!(
            after_tip, before_tip,
            "dest_ref must not advance on dirty preflight failure"
        );
    }

    // Restore clean `wt_topic`, now test colliding IGNORED file caught by checkout preflight BEFORE publish!
    fs::write(wt_topic.join("README.md"), "# Demo\n").unwrap();
    fs::write(wt_topic.join(".gitignore"), "ignored.out\n").unwrap();
    run_git(&wt_topic, &["add", ".gitignore"]);
    run_git(&wt_topic, &["commit", "-m", "ignore ignored.out"]);
    fs::write(wt_topic.join("ignored.out"), "precious ignored file\n").unwrap();

    fs::write(wt_t1.join("ignored.out"), "incoming ignored file\n").unwrap();
    run_git(&wt_t1, &["add", "-f", "ignored.out"]);
    run_git(&wt_t1, &["commit", "-m", "force add ignored.out"]);

    let before_tip_ignored = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        reference_exact(&opened, "refs/heads/topic/feat")
            .unwrap()
            .id
            .unwrap()
    };
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        let err = merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap_err();
        assert!(
            err.contains("checkout merged destination"),
            "expected checkout preflight failure on colliding ignored file, got: {err}"
        );
    }
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let after_tip = reference_exact(&opened, "refs/heads/topic/feat")
            .unwrap()
            .id
            .unwrap();
        assert_eq!(
            after_tip, before_tip_ignored,
            "dest_ref must NOT be published when destination checkout fails"
        );
        assert_eq!(
            fs::read_to_string(wt_topic.join("ignored.out")).unwrap(),
            "precious ignored file\n"
        );
    }

    // Remove the colliding ignored file; now merge from primary MUST succeed and sync `wt_topic`!
    fs::remove_file(wt_topic.join("ignored.out")).unwrap();
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }
    assert_eq!(
        fs::read_to_string(wt_topic.join("feat.txt")).unwrap(),
        "feature content\n"
    );
    assert_eq!(
        fs::read_to_string(wt_topic.join("ignored.out")).unwrap(),
        "incoming ignored file\n"
    );
    assert!(
        run_git(&wt_topic, &["status", "--porcelain"])
            .trim()
            .is_empty(),
        "linked destination worktree should be clean after sync"
    );
    assert!(
        !repo_dir.join("feat.txt").exists(),
        "caller primary checkout on main must not receive topic/feat files"
    );

    // 2. Primary worktree (`main`) synced when caller invokes `merge_task` from a linked task worktree!
    create_task_record(&repo_dir, &env, "T", 2, "Main work from linked wt", None);
    run_git(&repo_dir, &["branch", "task/t-2", "main"]);
    let wt_t2 = tmp.path().join("wt-t2");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t2.to_str().unwrap(), "task/t-2"],
    );
    fs::write(wt_t2.join("from-linked.txt"), "hello main\n").unwrap();
    run_git(&wt_t2, &["add", "from-linked.txt"]);
    run_git(&wt_t2, &["commit", "-m", "work from linked"]);

    {
        // Open from `wt_t2` (the linked task worktree), NOT primary `repo_dir`!
        let opened_from_linked = open_fail_closed(&wt_t2, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened_from_linked, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened_from_linked,
            &env,
            &mut store,
            2,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }
    assert_eq!(
        fs::read_to_string(repo_dir.join("from-linked.txt")).unwrap(),
        "hello main\n"
    );
    assert!(
        run_git(&repo_dir, &["status", "--porcelain"])
            .trim()
            .is_empty(),
        "primary destination worktree should be clean after cross-worktree merge"
    );
}

#[test]
fn merge_task_unchecked_out_dest_passes_common_dir_to_verifier() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo_with(&tmp, "T", Some("main"), true).0;
    let env = clean_env(tmp.path());

    // Create an UNCHECKED-OUT destination branch `topic/unchecked`.
    run_git(&repo_dir, &["branch", "topic/unchecked", "main"]);
    create_task_record(
        &repo_dir,
        &env,
        "T",
        1,
        "Signed unchecked merge",
        Some("topic/unchecked"),
    );

    // Create a signed commit on `task/t-1` using `write_signed_commit`.
    run_git(&repo_dir, &["branch", "task/t-1", "topic/unchecked"]);
    let wt_t1 = tmp.path().join("wt-t1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t1.to_str().unwrap(), "task/t-1"],
    );
    fs::write(wt_t1.join("signed.txt"), "signed\n").unwrap();
    run_git(&wt_t1, &["add", "signed.txt"]);
    run_git(&wt_t1, &["commit", "-m", "unsigned first"]);
    // Replace tip of task/t-1 with a signed commit having valid SSH signature armor.
    let signed_tip = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let cur_id = reference_exact(&opened, "refs/heads/task/t-1")
            .unwrap()
            .id
            .unwrap();
        let commit = opened.repo.find_commit(cur_id).unwrap();
        let tree_id = commit.tree_id().unwrap().detach();
        let parent_id = commit.parent_ids().next().unwrap().detach();
        let actor = ActorSignature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            unix_seconds: 1_717_245_000,
            offset_minutes: 0,
        };
        let payload = commit_buffer(
            &opened,
            tree_id,
            &[parent_id],
            &actor,
            &actor,
            "signed task\n",
        )
        .unwrap();
        let sig = b"-----BEGIN SSH SIGNATURE-----\n\nQUJDRA==\n-----END SSH SIGNATURE-----\n";
        write_signed_commit(&opened, &payload, sig).unwrap()
    };
    run_git(&wt_t1, &["reset", "--hard", &signed_tip.to_string()]);

    // Place relative `allowed_signers` ONLY inside `.git` (`common_dir`), NOT in `repo_dir` (`work_dir`)!
    let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();
    fs::write(
        common_dir.join("allowed_signers"),
        "alice@example.invalid ssh-ed25519 AAAA\n",
    )
    .unwrap();

    let pwd_log = tmp.path().join("verifier-pwd.log");
    let fake_ssh = tmp.path().join("fake-ssh-verify.sh");
    write_executable(
        &fake_ssh,
        &format!(
            r#"#!/bin/sh
pwd -P >> "{pwd_log}"
if [ ! -f "allowed_signers" ]; then
    echo "missing relative allowed_signers in $(pwd -P)" >&2
    exit 1
fi
if [ "$2" = "find-principals" ]; then
    echo 'alice@example.invalid'
    exit 0
fi
cat >/dev/null
echo 'Good "git" signature for alice@example.invalid with ED25519 key SHA256:abc'
"#,
            pwd_log = pwd_log.display()
        ),
    );

    run_git(&repo_dir, &["config", "merge.verifySignatures", "true"]);
    run_git(&repo_dir, &["config", "gpg.format", "ssh"]);
    run_git(
        &repo_dir,
        &["config", "gpg.ssh.program", fake_ssh.to_str().unwrap()],
    );
    // Relative path: MUST resolve against `opened.common_dir` when `topic/unchecked` is unchecked out!
    run_git(
        &repo_dir,
        &["config", "gpg.ssh.allowedSignersFile", "allowed_signers"],
    );

    // Run `merge_task` from primary worktree (`repo_dir`, checked out to `main`).
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }

    let pwds = fs::read_to_string(&pwd_log).unwrap();
    let expected_dir = common_dir.to_string_lossy();
    assert!(!pwds.trim().is_empty());
    for line in pwds.lines() {
        assert_eq!(
            line, expected_dir,
            "unchecked-out verifier must run in common_dir ({expected_dir}), not caller work_dir"
        );
    }
}

#[test]
fn merge_task_unchecked_out_dest_passes_common_dir_to_signer() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo_with(&tmp, "T", Some("main"), true).0;
    let env = clean_env(tmp.path());
    let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();

    // Advance `topic/unchecked` by one commit ahead of `main`, then switch back
    // to `main` so `topic/unchecked` is unchecked out and diverged from `task/t-1`.
    run_git(&repo_dir, &["checkout", "-b", "topic/unchecked", "main"]);
    fs::write(repo_dir.join("topic-base.txt"), "topic\n").unwrap();
    run_git(&repo_dir, &["add", "topic-base.txt"]);
    run_git(&repo_dir, &["commit", "-m", "advance topic"]);
    run_git(&repo_dir, &["checkout", "main"]);

    let topic_tip_before = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        reference_exact(&opened, "refs/heads/topic/unchecked")
            .unwrap()
            .id
            .unwrap()
    };

    let signer_pwd_log = tmp.path().join("signer-pwd.log");
    let fake_gpg_sign = tmp.path().join("fake-gpg-sign.sh");
    write_executable(
        &fake_gpg_sign,
        &format!(
            r#"#!/bin/sh
pwd -P >> "{pwd_log}"
cat >/dev/null
printf '[GNUPG:] SIG_CREATED D 1 8 00 1717245000 AAAA\n' >&2
printf -- '-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n-----END PGP SIGNATURE-----\n'
"#,
            pwd_log = signer_pwd_log.display()
        ),
    );
    let topic_cfg = tmp.path().join("topic-signing.gitconfig");
    fs::write(
        &topic_cfg,
        format!(
            "[commit]\n\tgpgsign = true\n[gpg]\n\tformat = openpgp\n\tprogram = {}\n",
            fake_gpg_sign.display()
        ),
    )
    .unwrap();
    run_git(
        &repo_dir,
        &[
            "config",
            "includeIf.onbranch:topic/unchecked.path",
            topic_cfg.to_str().unwrap(),
        ],
    );

    // Create task 1 from `main` (behind `topic/unchecked`, forcing a 3-way merge!).
    create_task_record(
        &repo_dir,
        &env,
        "T",
        1,
        "Diverged signed unchecked merge",
        Some("topic/unchecked"),
    );
    run_git(&repo_dir, &["branch", "task/t-1", "main"]);
    let wt_t1 = tmp.path().join("wt-t1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t1.to_str().unwrap(), "task/t-1"],
    );
    fs::write(wt_t1.join("side2.txt"), "side2\n").unwrap();
    run_git(&wt_t1, &["add", "side2.txt"]);
    run_git(&wt_t1, &["commit", "-m", "side2"]);

    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }

    let signer_pwds = fs::read_to_string(&signer_pwd_log).unwrap();
    let expected_dir = common_dir.to_string_lossy();
    assert!(!signer_pwds.trim().is_empty());
    for line in signer_pwds.lines() {
        assert_eq!(
            line, expected_dir,
            "unchecked-out signer must run in common_dir ({expected_dir}), not caller work_dir"
        );
    }
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let topic_tip_after = reference_exact(&opened, "refs/heads/topic/unchecked")
        .unwrap()
        .id
        .unwrap();
    assert_ne!(topic_tip_after, topic_tip_before);
    let merge_commit = opened.repo.find_commit(topic_tip_after).unwrap();
    assert_eq!(
        merge_commit.parent_ids().count(),
        2,
        "expected a 3-way merge commit on topic/unchecked"
    );
}

#[test]
fn merge_task_bare_repo_worktrees_layout_syncs_linked_dest_worktree() {
    let tmp = TempDir::new().unwrap();
    let container = tmp.path().join("container");
    let bare_git = container.join(".git");
    fs::create_dir_all(&bare_git).unwrap();
    run_git(&bare_git, &["init", "--bare", "-b", "main"]);

    // Seed an initial commit via a linked `main` worktree.
    let main_wt = container.join("main");
    run_git(
        &bare_git,
        &[
            "worktree",
            "add",
            "--orphan",
            "-b",
            "main",
            main_wt.to_str().unwrap(),
        ],
    );
    fs::write(main_wt.join("README.md"), "hello\n").unwrap();
    run_git(&main_wt, &["add", "README.md"]);
    run_git(&main_wt, &["commit", "-m", "initial"]);

    let env = clean_env(tmp.path());
    {
        let opened = open_fail_closed(&main_wt, &env, &OpenHooks::default()).unwrap();
        let _ = TaskStore::init(&opened, &env, "B", Some("main"), &test_sig_env(), true).unwrap();
    }
    create_task_record(&main_wt, &env, "B", 1, "Bare layout merge", None);
    run_git(&main_wt, &["branch", "task/b-1", "main"]);
    let wt_b1 = container.join("wt-b1");
    run_git(
        &main_wt,
        &["worktree", "add", wt_b1.to_str().unwrap(), "task/b-1"],
    );
    fs::write(wt_b1.join("bare-sync.txt"), "synced\n").unwrap();
    run_git(&wt_b1, &["add", "bare-sync.txt"]);
    run_git(&wt_b1, &["commit", "-m", "add bare-sync"]);

    // Merge from `wt_b1` (NOT `main_wt`) in a bare repository + worktrees layout.
    {
        let opened = open_fail_closed(&wt_b1, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }
    assert_eq!(
        fs::read_to_string(main_wt.join("bare-sync.txt")).unwrap(),
        "synced\n"
    );
    assert!(
        run_git(&main_wt, &["status", "--porcelain"])
            .trim()
            .is_empty()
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
fn auto_removal_protects_nested_uppercase_dot_git_repo() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::write(repo.join(".gitignore"), "ignored-dir/\n").unwrap();
    run_git(&repo, &["add", ".gitignore"]);
    run_git(&repo, &["commit", "-m", "ignore dir"]);

    let (code, _, err) = invoke(&repo, &home, &["create", "Nested upper git", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let wt = add_task_worktree(&repo, &tmp, "wt-nested-upper-git", "task/mrg-1", "main");
    fs::write(wt.join("c.txt"), "c\n").unwrap();
    run_git(&wt, &["add", "c.txt"]);
    run_git(&wt, &["commit", "-m", "c"]);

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
fn merge_lock_not_held_across_pre_and_post_merge_hooks() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(&repo, &home, &["create", "Hook lock check", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-hook-lock", "task/mrg-1", "main");
    fs::write(wt.join("task.txt"), "task\n").unwrap();
    run_git(&wt, &["add", "task.txt"]);
    run_git(&wt, &["commit", "-m", "task commit"]);

    // Diverge main so a 3-way merge executes all four hooks:
    // pre-merge-commit, prepare-commit-msg, commit-msg, and post-merge.
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "main commit"]);

    let hooks_dir = home.join("hooks-lock-check");
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );

    let hook_names = [
        "pre-merge-commit",
        "prepare-commit-msg",
        "commit-msg",
        "post-merge",
    ];
    for hook_name in hook_names {
        let json_out = home.join(format!("status-{hook_name}.json"));
        let cleanup_check = if hook_name == "pre-merge-commit" {
            format!(
                "(cd '{}' && '{}' cleanup --apply)\n",
                repo.display(),
                TASKS_BIN
            )
        } else {
            String::new()
        };
        write_hook(
            &hooks_dir,
            hook_name,
            &format!(
                "#!/bin/sh\nset -e\n(cd '{}' && '{}' status --json) > '{}'\n{cleanup_check}",
                repo.display(),
                TASKS_BIN,
                json_out.display(),
            ),
        );
    }

    let out = tasks_cmd(&repo, &home)
        .args(["merge", "1"])
        .output()
        .expect("spawn tasks merge");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tasks merge failed:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains("MRG-1 (Hook lock check) merged into local main."),
        "stdout={stdout}"
    );
    assert!(
        !stderr.contains("post-merge failed"),
        "post-merge must succeed cleanly:\nstderr={stderr}"
    );

    for hook_name in hook_names {
        let json_out = home.join(format!("status-{hook_name}.json"));
        let raw = fs::read_to_string(&json_out)
            .unwrap_or_else(|e| panic!("missing status JSON for {hook_name}: {e}"));
        let parsed: serde_json::Value = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("invalid status JSON for {hook_name}: {e}\nraw={raw}"));
        assert_eq!(
            parsed["merging"],
            serde_json::Value::Bool(false),
            "merge.lock must NOT be held during {hook_name}; status JSON:\n{raw}"
        );
    }
}

#[test]
fn concurrent_metadata_update_during_pre_merge_commit_fails_cas_without_overwriting() {
    // 1. Concurrent close of the task on `refs/heads/tasks` (keeping the same `Topic:`)
    //    during `pre-merge-commit` must fail CAS publication cleanly rather than
    //    silently overwriting the ticket to `Status: merged` or `Status: blocked`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Stale close", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-stale-close", "task/mrg-1", "main");
        fs::write(wt.join("task.txt"), "task\n").unwrap();
        run_git(&wt, &["add", "task.txt"]);
        run_git(&wt, &["commit", "-m", "task commit"]);

        // Diverge main so 3-way merge runs `pre-merge-commit`.
        fs::write(repo.join("main.txt"), "main\n").unwrap();
        run_git(&repo, &["add", "main.txt"]);
        run_git(&repo, &["commit", "-m", "main commit"]);

        let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
        let tasks_dir = repo.join("tasks");
        let task_file = tasks_dir.join("MRG-1 Stale close.md");
        let post_merge_marker = home.join("post-merge-should-not-run");

        let hooks_dir = home.join("hooks-stale-close");
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
        );
        write_hook(
            &hooks_dir,
            "pre-merge-commit",
            &format!(
                r#"#!/bin/sh
set -e
awk '{{ if ($0 == "Status: open") print "Status: closed"; else print }}' '{task_file}' > '{task_file}.tmp'
mv '{task_file}.tmp' '{task_file}'
git -C '{tasks_dir}' add .
git -C '{tasks_dir}' -c commit.gpgsign=false -c user.name=Concurrent -c user.email=concurrent@example.com commit -q -m "concurrent close MRG-1"
"#,
                task_file = task_file.display(),
                tasks_dir = tasks_dir.display(),
            ),
        );
        write_hook(
            &hooks_dir,
            "post-merge",
            &format!("#!/bin/sh\ntouch '{}'\n", post_merge_marker.display()),
        );

        let (code, _, err) = run_tasks_piped(&repo, &home, &["merge", "1"], &[]);
        assert_eq!(
            code, 1,
            "merge must fail when refs/heads/tasks updates the task during pre-merge-commit"
        );
        assert!(
            err.contains("refs/heads/tasks"),
            "expected stale refs/heads/tasks CAS diagnostic, got:\n{err}"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "main"]).trim(),
            before_main,
            "main must remain untouched when metadata CAS fails"
        );
        assert!(
            !post_merge_marker.exists(),
            "post-merge must not run when publication is rejected"
        );

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        let ticket = store.read(1).unwrap();
        assert_eq!(
            ticket.status, "closed",
            "concurrent Status: closed must be preserved, not overwritten:\n{}",
            ticket.content
        );
        assert!(
            fs::read_to_string(&task_file)
                .unwrap()
                .contains("Status: closed"),
            "tasks/ worktree must still show Status: closed"
        );
    }

    // 2. Concurrent `.tasks.yml` edit on `refs/heads/tasks` during `pre-merge-commit`
    //    must also fail CAS publication cleanly without mutating `main`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        run_git(&repo, &["branch", "develop", "main"]);
        let (code, _, err) = invoke(&repo, &home, &["create", "Stale config", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-stale-cfg", "task/mrg-1", "main");
        fs::write(wt.join("task.txt"), "task\n").unwrap();
        run_git(&wt, &["add", "task.txt"]);
        run_git(&wt, &["commit", "-m", "task commit"]);

        fs::write(repo.join("main.txt"), "main\n").unwrap();
        run_git(&repo, &["add", "main.txt"]);
        run_git(&repo, &["commit", "-m", "main commit"]);

        let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
        let tasks_dir = repo.join("tasks");
        let cfg_file = tasks_dir.join(".tasks.yml");

        let hooks_dir = home.join("hooks-stale-cfg");
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
        );
        write_hook(
            &hooks_dir,
            "pre-merge-commit",
            &format!(
                r#"#!/bin/sh
set -e
printf 'prefix: MRG\ndefault_target_branch: develop\n' > '{cfg_file}'
git -C '{tasks_dir}' add .tasks.yml
git -C '{tasks_dir}' -c commit.gpgsign=false -c user.name=Concurrent -c user.email=concurrent@example.com commit -q -m "retarget default branch"
"#,
                cfg_file = cfg_file.display(),
                tasks_dir = tasks_dir.display(),
            ),
        );

        let (code, _, err) = run_tasks_piped(&repo, &home, &["merge", "1"], &[]);
        assert_eq!(
            code, 1,
            "merge must fail when .tasks.yml changes during pre-merge-commit"
        );
        assert!(
            err.contains("refs/heads/tasks"),
            "expected stale refs/heads/tasks CAS diagnostic, got:\n{err}"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "main"]).trim(),
            before_main,
            "main must remain untouched when .tasks.yml changes during hooks"
        );
        assert!(
            fs::read_to_string(&cfg_file)
                .unwrap()
                .contains("default_target_branch: develop")
        );
    }

    // 3. Concurrent destination branch advance while unlocked during `pre-merge-commit`
    //    is detected under `merge.lock` and cleanly retried against the new tip.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Dest moved", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-dest-moved", "task/mrg-1", "main");
        fs::write(wt.join("task.txt"), "from task\n").unwrap();
        run_git(&wt, &["add", "task.txt"]);
        run_git(&wt, &["commit", "-m", "task commit"]);

        fs::write(repo.join("main1.txt"), "main 1\n").unwrap();
        run_git(&repo, &["add", "main1.txt"]);
        run_git(&repo, &["commit", "-m", "main commit 1"]);

        let once_marker = home.join("moved-once");
        let hook_count = home.join("hook-runs.log");
        let hooks_dir = home.join("hooks-dest-moved");
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
        );
        write_hook(
            &hooks_dir,
            "pre-merge-commit",
            &format!(
                r#"#!/bin/sh
set -e
echo run >> '{hook_count}'
if [ ! -f '{once_marker}' ]; then
    touch '{once_marker}'
    printf 'concurrent main\n' > '{repo}/main2.txt'
    git -C '{repo}' add main2.txt
    git -C '{repo}' -c commit.gpgsign=false -c user.name=Concurrent -c user.email=concurrent@example.com commit -q -m "concurrent main commit"
fi
"#,
                hook_count = hook_count.display(),
                once_marker = once_marker.display(),
                repo = repo.display(),
            ),
        );

        let (code, out, err) = run_tasks_piped(&repo, &home, &["merge", "1"], &[]);
        assert_eq!(
            code, 0,
            "merge must retry cleanly when dest_ref moves while unlocked:\nout={out}\nerr={err}"
        );
        assert_eq!(
            fs::read_to_string(repo.join("main1.txt")).unwrap(),
            "main 1\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join("main2.txt")).unwrap(),
            "concurrent main\n"
        );
        assert_eq!(
            fs::read_to_string(repo.join("task.txt")).unwrap(),
            "from task\n"
        );
        assert_eq!(
            fs::read_to_string(&hook_count).unwrap().lines().count(),
            2,
            "pre-merge-commit should re-run on the rebuilt merge commit after dest_ref moved"
        );
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.read(1).unwrap().status, "merged");
    }
}

#[test]
fn hook_dirtied_ticket_during_pre_merge_commit_fails_as_stale_metadata_without_blocking() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(&repo, &home, &["create", "Hook dirty draft", "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-hook-dirty", "task/mrg-1", "main");
    fs::write(wt.join("task.txt"), "task\n").unwrap();
    run_git(&wt, &["add", "task.txt"]);
    run_git(&wt, &["commit", "-m", "task commit"]);

    // Diverge main so 3-way merge runs `pre-merge-commit`.
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "main commit"]);

    let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    let before_tasks_head = run_git(&repo, &["rev-parse", "refs/heads/tasks"])
        .trim()
        .to_owned();
    let task_file = repo.join("tasks/MRG-1 Hook dirty draft.md");
    let original_ticket = fs::read_to_string(&task_file).unwrap();
    let draft_line = "Uncommitted draft edit from pre-merge-commit";
    let expected_draft = format!("{original_ticket}\n{draft_line}\n");
    let post_merge_marker = home.join("post-merge-should-not-run");

    let hooks_dir = home.join("hooks-dirty-ticket");
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    write_hook(
        &hooks_dir,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\nset -e\nprintf '\\n{draft_line}\\n' >> '{}'\n",
            task_file.display(),
        ),
    );
    write_hook(
        &hooks_dir,
        "post-merge",
        &format!("#!/bin/sh\ntouch '{}'\n", post_merge_marker.display()),
    );

    let (code, _, err) = run_tasks_piped(&repo, &home, &["merge", "1"], &[]);
    assert_eq!(
        code, 1,
        "merge must fail when pre-merge-commit leaves uncommitted edits on the ticket"
    );
    assert_eq!(
        err.matches("has uncommitted changes on selected paths")
            .count(),
        1,
        "dirty-ticket error should be reported once without a secondary blocked-recording error, got:\n{err}"
    );
    assert!(
        !err.contains("blocked"),
        "merge must not attempt or report blocked-status recording for a hook-dirtied ticket, got:\n{err}"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "main"]).trim(),
        before_main,
        "main must remain untouched when the ticket is dirtied during pre-merge-commit"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "refs/heads/tasks"]).trim(),
        before_tasks_head,
        "refs/heads/tasks must not be updated to blocked when the ticket is dirtied"
    );
    assert!(
        !post_merge_marker.exists(),
        "post-merge must not run when publication is rejected"
    );
    assert_eq!(
        fs::read_to_string(&task_file).unwrap(),
        expected_draft,
        "uncommitted draft edit in tasks/ must be preserved verbatim"
    );

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let ticket = store.read(1).unwrap();
    assert_eq!(
        ticket.status, "open",
        "committed ticket status must remain open, not blocked:\n{}",
        ticket.content
    );
    let state_dir = repo_state_dir(&opened.common_dir);
    assert!(
        read_task_session(&state_dir, 1).unwrap().is_none(),
        "StaleMetadata abort should not write a blocked session failure reason"
    );
}

struct PreAutoRemoveWriter<F> {
    buf: Vec<u8>,
    on_merged_headline: Option<F>,
}

impl<F: FnOnce()> PreAutoRemoveWriter<F> {
    fn new(on_merged_headline: F) -> Self {
        Self {
            buf: Vec::new(),
            on_merged_headline: Some(on_merged_headline),
        }
    }
}

impl<F: FnOnce()> Write for PreAutoRemoveWriter<F> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if self.on_merged_headline.is_some()
            && String::from_utf8_lossy(&self.buf).contains("merged into local ")
        {
            if let Some(cb) = self.on_merged_headline.take() {
                cb();
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn auto_removal_protects_uncommitted_working_topics_and_rejects_corrupt_working_tickets() {
    // 1. An uncommitted ticket in `tasks/` specifying `Topic: task/mrg-1` must
    //    prevent post-merge auto-removal from deleting the task checkout.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Working topic", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-working-topic", "task/mrg-1", "main");
        fs::write(wt.join("feat.txt"), "feat\n").unwrap();
        run_git(&wt, &["add", "feat.txt"]);
        run_git(&wt, &["commit", "-m", "feat"]);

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
        let (code, _, err) = invoke(&repo, &home, &["create", "Corrupt sibling", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-corrupt-sibling", "task/mrg-1", "main");
        fs::write(wt.join("feat.txt"), "feat\n").unwrap();
        run_git(&wt, &["add", "feat.txt"]);
        run_git(&wt, &["commit", "-m", "feat"]);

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
fn auto_removal_fails_closed_on_ticket_read_errors_and_pinned_refs() {
    // Helper: runs `merge_task_with_presentation_and_cwd` with `mutate` invoked
    // right after `commit_status_for_topic` and immediately before
    // `auto_remove_merged_checkout`.
    fn run_with_pre_removal_mutation(
        label: &str,
        mutate: impl FnOnce(&Path, &Path, &Path),
        expected_err_substr: &str,
    ) {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", label, "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-case", "task/mrg-1", "main");
        fs::write(wt.join("feat.txt"), "feat\n").unwrap();
        run_git(&wt, &["add", "feat.txt"]);
        run_git(&wt, &["commit", "-m", "feat"]);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let ticket_path = repo.join("tasks").join(format!("MRG-1 {label}.md"));
        let repo_clone = repo.clone();
        let wt_clone = wt.clone();
        let mut out = PreAutoRemoveWriter::new(move || {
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

        let out_str = String::from_utf8_lossy(&out.buf);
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

    // 1. Committed merge conflict markers in the ticket file.
    run_with_pre_removal_mutation(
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

    // 2. Duplicate ticket file for the same number.
    run_with_pre_removal_mutation(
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

    // 3. Invalid UTF-8 bytes in the ticket file.
    run_with_pre_removal_mutation(
        "Invalid utf8",
        |_, ticket_path, _| {
            fs::write(ticket_path, [0xff, 0xfe, 0x00]).unwrap();
        },
        "UTF-8",
    );

    // 4. Missing checked-out ticket file (still committed on `refs/heads/tasks`).
    run_with_pre_removal_mutation(
        "Missing file",
        |_, ticket_path, _| {
            fs::remove_file(ticket_path).unwrap();
        },
        "missing from the shared checkout",
    );

    // 5. Destination branch rewound after publication (no longer contains task tip).
    run_with_pre_removal_mutation(
        "Rewound dest",
        |repo, _, _| {
            let parent = run_git(repo, &["rev-parse", "main~1"]).trim().to_owned();
            run_git(repo, &["update-ref", "refs/heads/main", &parent]);
        },
        "branch is not merged into local main",
    );

    // 6. Source branch moved before auto-removal (pinned by `RefTransaction::lock_refs`).
    run_with_pre_removal_mutation(
        "Moved source",
        |_, _, wt| {
            fs::write(wt.join("extra.txt"), "extra\n").unwrap();
            run_git(wt, &["add", "extra.txt"]);
            run_git(wt, &["commit", "-m", "extra commit"]);
        },
        "refs/heads/task/mrg-1",
    );

    // 7. Concurrent locks on `refs/heads/tasks`, `dest_ref`, or `source.head.branch`
    //    held across auto-removal each fail `RefTransaction::lock_refs` and keep the checkout.
    for locked_ref in [
        "refs/heads/tasks",
        "refs/heads/main",
        "refs/heads/task/mrg-1",
    ] {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Locked ref", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-locked-ref", "task/mrg-1", "main");
        fs::write(wt.join("feat.txt"), "feat\n").unwrap();
        run_git(&wt, &["add", "feat.txt"]);
        run_git(&wt, &["commit", "-m", "feat"]);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();

        struct LockingWriter<'a> {
            buf: Vec<u8>,
            opened: &'a tasks::discovery::OpenedRepository,
            locked_ref: &'static str,
            held_tx: Option<RefTransaction<'a>>,
        }
        impl Write for LockingWriter<'_> {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.buf.extend_from_slice(data);
                if self.held_tx.is_none()
                    && String::from_utf8_lossy(&self.buf).contains("merged into local ")
                {
                    let head = reference_exact(self.opened, self.locked_ref)
                        .unwrap()
                        .id
                        .unwrap();
                    let mut expected = BTreeMap::new();
                    expected.insert(self.locked_ref.to_string(), Some(head));
                    self.held_tx = Some(RefTransaction::lock_refs(self.opened, &expected).unwrap());
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut out = LockingWriter {
            buf: Vec::new(),
            opened: &opened,
            locked_ref,
            held_tx: None,
        };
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
            out.held_tx.is_some(),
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

    let mut out = PreAutoRemoveWriter::new(move || {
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
    let out_str = String::from_utf8_lossy(&out.buf);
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
fn publish_merge_phase2_coordinates_with_metadata_lock_and_external_store_ref_lock() {
    // 1. Metadata lock + `refs/heads/tasks.lock` held right as `publish_merge`
    //    enters Phase 2 (the exact race window between Worker A's
    //    `commit_status_for_topic` and Worker B's Phase 2 `RefTransaction::prepare`):
    //    Phase 2 waits on `metadata_lock_path` after acquiring `merge.lock`, then
    //    catches up to the unrelated `refs/heads/tasks` advance without failing or
    //    marking the task `blocked`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Worker B task", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let (code, _, err) = invoke(&repo, &home, &["create", "Worker A task", "--body", "a"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-phase2-meta", "task/mrg-1", "main");
        fs::write(wt.join("worker-b.txt"), "worker b\n").unwrap();
        run_git(&wt, &["add", "worker-b.txt"]);
        run_git(&wt, &["commit", "-m", "worker b commit"]);

        // Diverge `main` so a 3-way merge runs `pre-merge-commit` right before Phase 2.
        fs::write(repo.join("main.txt"), "main\n").unwrap();
        run_git(&repo, &["add", "main.txt"]);
        run_git(&repo, &["commit", "-m", "main commit"]);

        let hook_ready = home.join("phase2-hook-ready");
        let hook_go = home.join("phase2-hook-go");
        let hooks_dir = home.join("hooks-phase2-meta");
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

        let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let state_dir = repo_state_dir(&opened.common_dir);
        let merge_lock_path = state_dir.join("merge.lock");
        let meta_lock_path = metadata_lock_path(&opened.common_dir);

        let child = ChildGuard::new(
            tasks_cmd(&repo, &home)
                .args(["merge", "1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn tasks merge 1"),
        );

        wait_until(Duration::from_secs(15), "pre-merge-commit ready", || {
            hook_ready.exists()
        });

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

        fs::write(&hook_go, "go\n").unwrap();

        // Wait until `tasks merge 1` enters Phase 2 (`merge.lock` held while blocked
        // on `metadata_lock`).
        wait_until(
            Duration::from_secs(15),
            "worker B acquiring merge.lock in Phase 2",
            || probe_lock_held(&merge_lock_path).unwrap_or(false),
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "main"]).trim(),
            before_main,
            "main must not advance while metadata_lock is held"
        );

        // Publish Worker A's metadata update and mirror `tasks/` worktree before
        // dropping `metadata_lock`.
        tasks_tx.commit().unwrap();
        fs::write(repo.join("tasks/MRG-2 Worker A task.md"), updated_task2).unwrap();
        run_git(&repo.join("tasks"), &["reset", "--mixed", "-q", "HEAD"]);
        drop(held_meta_lock);

        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "tasks merge 1 must succeed after metadata_lock contention:\nstdout={stdout}\nstderr={stderr}"
        );
        assert_eq!(
            fs::read_to_string(repo.join("worker-b.txt")).unwrap(),
            "worker b\n"
        );
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.read(1).unwrap().status, "merged");
        assert_eq!(store.read(2).unwrap().status, "merged");
    }

    // 2. External transient `refs/heads/tasks.lock` held WITHOUT `metadata_lock`
    //    (simulating an external `git` process): Phase 2 retries `RefTxError::Locked`
    //    cleanly until the external lock clears and still fails closed if the
    //    external commit modified the merging task.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "External lock", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-ext-lock", "task/mrg-1", "main");
        fs::write(wt.join("ext.txt"), "ext\n").unwrap();
        run_git(&wt, &["add", "ext.txt"]);
        run_git(&wt, &["commit", "-m", "ext commit"]);

        fs::write(repo.join("main.txt"), "main\n").unwrap();
        run_git(&repo, &["add", "main.txt"]);
        run_git(&repo, &["commit", "-m", "main commit"]);

        let hook_ready = home.join("ext-hook-ready");
        let hook_go = home.join("ext-hook-go");
        let hooks_dir = home.join("hooks-ext-lock");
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

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let state_dir = repo_state_dir(&opened.common_dir);
        let merge_lock_path = state_dir.join("merge.lock");
        let meta_lock_path = metadata_lock_path(&opened.common_dir);

        let child = ChildGuard::new(
            tasks_cmd(&repo, &home)
                .args(["merge", "1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn tasks merge 1"),
        );

        wait_until(
            Duration::from_secs(15),
            "ext pre-merge-commit ready",
            || hook_ready.exists(),
        );

        // Hold ONLY `refs/heads/tasks.lock` (no `metadata_lock`), then let Phase 2 proceed.
        let tasks_head = reference_exact(&opened, "refs/heads/tasks")
            .unwrap()
            .id
            .unwrap();
        let mut expected = BTreeMap::new();
        expected.insert("refs/heads/tasks".to_string(), Some(tasks_head));
        let ext_lock = RefTransaction::lock_refs(&opened, &expected).unwrap();

        fs::write(&hook_go, "go\n").unwrap();

        // Wait until `tasks merge 1` holds BOTH `merge.lock` and `metadata_lock`,
        // proving it has entered the Phase 2 `RefTransaction::prepare` retry loop.
        wait_until(
            Duration::from_secs(15),
            "worker entering Phase 2 with both merge.lock and metadata_lock",
            || {
                probe_lock_held(&merge_lock_path).unwrap_or(false)
                    && probe_lock_held(&meta_lock_path).unwrap_or(false)
            },
        );
        std::thread::sleep(Duration::from_millis(50));
        drop(ext_lock);

        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "tasks merge 1 must retry transient external refs/heads/tasks.lock:\nstdout={stdout}\nstderr={stderr}"
        );
        assert_eq!(fs::read_to_string(repo.join("ext.txt")).unwrap(), "ext\n");
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.read(1).unwrap().status, "merged");
    }

    // 3. Neither `merge.lock` nor `metadata_lock` is held across any of the four
    //    external Git hooks (`pre-merge-commit`, `prepare-commit-msg`,
    //    `commit-msg`, `post-merge`): running `tasks create` inside every hook
    //    (and `tasks cleanup --apply` inside `pre-merge-commit`) succeeds cleanly
    //    without deadlock or stale-lock failure.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo(&tmp, "MRG");
        let (code, _, err) = invoke(&repo, &home, &["create", "Hooks unlocked", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let wt = add_task_worktree(&repo, &tmp, "wt-hooks-unlocked", "task/mrg-1", "main");
        fs::write(wt.join("hooked.txt"), "hooked\n").unwrap();
        run_git(&wt, &["add", "hooked.txt"]);
        run_git(&wt, &["commit", "-m", "hooked commit"]);

        fs::write(repo.join("main.txt"), "main\n").unwrap();
        run_git(&repo, &["add", "main.txt"]);
        run_git(&repo, &["commit", "-m", "main commit"]);

        let hooks_dir = home.join("hooks-meta-unlocked");
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
        );
        for hook_name in [
            "pre-merge-commit",
            "prepare-commit-msg",
            "commit-msg",
            "post-merge",
        ] {
            let cleanup = if hook_name == "pre-merge-commit" {
                format!(
                    "(cd '{}' && '{}' cleanup --apply)\n",
                    repo.display(),
                    TASKS_BIN
                )
            } else {
                String::new()
            };
            write_hook(
                &hooks_dir,
                hook_name,
                &format!(
                    "#!/bin/sh\nset -e\n(cd '{}' && '{}' create 'Created in {hook_name}' --body 'hook')\n{cleanup}",
                    repo.display(),
                    TASKS_BIN,
                ),
            );
        }

        let out = tasks_cmd(&repo, &home)
            .args(["merge", "1"])
            .output()
            .expect("spawn tasks merge 1");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "merge must succeed when all four hooks run tasks create:\nstdout={stdout}\nstderr={stderr}"
        );
        assert!(
            !stderr.contains("post-merge failed"),
            "post-merge must succeed cleanly:\nstderr={stderr}"
        );
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.read(1).unwrap().status, "merged");
        for n in 2..=5 {
            assert_eq!(store.read(n).unwrap().status, "open");
        }
    }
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
