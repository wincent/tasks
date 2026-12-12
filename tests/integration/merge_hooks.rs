use std::fs;

use crate::fixtures::{
    TASKS_BIN, add_task_worktree, clean_env, init_tasks_repo, invoke_cli as invoke, run_git,
    run_tasks_piped, tasks_cmd, write_hook,
};
use tasks::cli::workflow::{read_task_session, resolve_hooks_dir, run_hook_if_present_streaming};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::state::repo_state_dir;
use tasks::store::TaskStore;
use tempfile::TempDir;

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
fn merge_hooks_release_merge_and_metadata_locks_for_tasks_create_and_cleanup() {
    // Neither `merge.lock` nor `metadata_lock` is held across any of the four
    // external Git hooks (`pre-merge-commit`, `prepare-commit-msg`,
    // `commit-msg`, `post-merge`): running `tasks create` inside every hook
    // (and `tasks cleanup --apply` inside `pre-merge-commit`) succeeds cleanly
    // without deadlock or stale-lock failure.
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
