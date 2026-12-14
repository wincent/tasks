use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use crate::fixtures::{
    ChildGuard, FakeSshVerifierOpts, TASKS_BIN, add_task_worktree, clean_env, init_tasks_repo,
    init_tasks_repo_with, invoke_cli, run_git, run_tasks_piped, tasks_cmd, test_sig_env,
    wait_until, write_fake_ssh_verifier, write_hook,
};
use tasks::cli::workflow::{read_task_session, resolve_hooks_dir, run_hook_if_present_streaming};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::reference_exact;
use tasks::state::{StateLock, ensure_state_dir, repo_state_dir};
use tasks::store::TaskStore;
use tasks::transactions::{commit_buffer, write_signed_commit};
use tasks::worktrees::ActorSignature;
use tempfile::TempDir;

#[test]
fn merge_hooks_order_staging_message_editing_and_post_merge_warning() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Hooked merge", "--body", "b"]);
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

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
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
    let (code, _, err) = invoke_cli(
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

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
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
        let (code, _, err) = invoke_cli(&repo, &home, &["create", "Abort hook", "--body", "b"]);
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

        let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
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
        let (code, _, err) = invoke_cli(&repo, &home, &["create", "Symlink msg", "--body", "b"]);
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
        let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 1);
        assert!(!err.contains("TOP_SECRET_SENTINEL"), "{err}");
    }
}

#[test]
fn post_merge_hook_skipped_when_dest_unchecked_out_or_already_ancestor() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["branch", "topic/unchecked", "main"]);
    let (code, _, err) = invoke_cli(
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

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out} err={err}");
    assert!(
        !marker.exists(),
        "post-merge must NOT fall back to caller worktree when destination is unchecked-out"
    );

    // Now rerun `tasks merge 2` on already-merged main task (checked out in repo):
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Already merged", "--body", "b"]);
    assert_eq!(code, 0, "{err}");
    let _wt2 = add_task_worktree(&repo, &tmp, "wt-a", "task/mrg-2", "main");
    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "2"]);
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
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Stray hook file", "--body", "b"]);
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

    let (code, _, err) = invoke_cli(&repo, &home, &["merge", "1"]);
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
    let (code, _, err) = invoke_cli(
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
fn fast_forward_rejects_valueless_hooks_path_in_destination_worktree() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["config", "extensions.worktreeConfig", "true"]);

    let dest = add_task_worktree(&repo, &tmp, "wt-dest", "topic/hooks", "main");
    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Forward hooks",
            "--topic",
            "topic/hooks",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let source = add_task_worktree(&repo, &tmp, "wt-task", "task/mrg-1", "topic/hooks");
    fs::write(source.join("task.txt"), "task\n").unwrap();
    run_git(&source, &["add", "task.txt"]);
    run_git(&source, &["commit", "-m", "task commit"]);
    let dest_tip = run_git(&repo, &["rev-parse", "topic/hooks"]);
    let source_tip = run_git(&repo, &["rev-parse", "task/mrg-1"]);
    let dest_admin = repo.join(".git/worktrees/wt-dest");
    let dest_index = dest_admin.join("index");
    let before_index = fs::read(&dest_index).unwrap();
    let dest_config = dest_admin.join("config.worktree");
    fs::write(&dest_config, "[core]\n\thooksPath\n").unwrap();

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1, "out={out}\nerr={err}");
    assert!(err.contains("core.hooksPath requires a value"), "{err}");
    assert_eq!(run_git(&repo, &["rev-parse", "topic/hooks"]), dest_tip);
    assert_eq!(run_git(&repo, &["rev-parse", "task/mrg-1"]), source_tip);
    assert!(!dest.join("task.txt").exists());
    assert_eq!(fs::read(dest_index).unwrap(), before_index);

    // An explicitly empty winner disables hooks, even over a valueless entry.
    // The caller's private config must not affect the destination.
    fs::write(dest_config, "[core]\n\thooksPath\n\thooksPath =\n").unwrap();
    fs::write(repo.join(".git/config.worktree"), "[core]\n\thooksPath\n").unwrap();
    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert_eq!(run_git(&repo, &["rev-parse", "topic/hooks"]), source_tip);
}

#[test]
fn fast_forward_rejects_valueless_hooks_path_in_unchecked_out_destination() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["branch", "topic/hooks", "main"]);
    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Forward hooks",
            "--topic",
            "topic/hooks",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let source = add_task_worktree(&repo, &tmp, "wt-task", "task/mrg-1", "topic/hooks");
    fs::write(source.join("task.txt"), "task\n").unwrap();
    run_git(&source, &["add", "task.txt"]);
    run_git(&source, &["commit", "-m", "task commit"]);
    let before = run_git(&repo, &["rev-parse", "topic/hooks", "task/mrg-1"]);

    let dest_config = home.join("dest.gitconfig");
    fs::write(&dest_config, "[core]\n\thooksPath\n").unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.onbranch:topic/hooks.path",
            dest_config.to_str().unwrap(),
        ],
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1, "out={out}\nerr={err}");
    assert!(err.contains("core.hooksPath requires a value"), "{err}");
    assert_eq!(
        run_git(&repo, &["rev-parse", "topic/hooks", "task/mrg-1"]),
        before
    );
}

#[test]
fn fast_forward_unchecked_out_destination_rejects_hooks_path_invalidated_during_merge_lock_wait() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["branch", "topic/hooks", "main"]);
    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Forward hooks lock wait",
            "--topic",
            "topic/hooks",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let source = add_task_worktree(&repo, &tmp, "wt-task", "task/mrg-1", "topic/hooks");
    fs::write(source.join("task.txt"), "task\n").unwrap();
    run_git(&source, &["add", "task.txt"]);
    run_git(&source, &["commit", "-m", "task commit"]);

    // Sign the task commit so Phase 1's destination signature verifier proves
    // `evaluate_branch_config` already ran with the valid config before we
    // invalidate `core.hooksPath` while holding `merge.lock`.
    let env = clean_env(&home);
    let (signed_tip, state_dir) = {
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
        (
            write_signed_commit(&opened, &payload, sig).unwrap(),
            repo_state_dir(&opened.common_dir),
        )
    };
    run_git(&source, &["reset", "--hard", &signed_tip.to_string()]);
    let before = run_git(&repo, &["rev-parse", "topic/hooks", "task/mrg-1"]);

    let allowed = tmp.path().join("allowed_signers");
    fs::write(&allowed, "alice@example.invalid ssh-ed25519 AAAA\n").unwrap();
    let verifier_log = tmp.path().join("verifier.log");
    let fake_ssh = tmp.path().join("fake-ssh-verify.sh");
    write_fake_ssh_verifier(
        &fake_ssh,
        FakeSshVerifierOpts {
            pwd_log: Some(&verifier_log),
            ..FakeSshVerifierOpts::default()
        },
    );

    let dest_config = home.join("dest.gitconfig");
    fs::write(
        &dest_config,
        format!(
            "[core]\n\thooksPath =\n[merge]\n\tverifySignatures = true\n[gpg]\n\tformat = ssh\n[gpg \"ssh\"]\n\tprogram = {}\n\tallowedSignersFile = {}\n",
            fake_ssh.display(),
            allowed.display()
        ),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.onbranch:topic/hooks.path",
            dest_config.to_str().unwrap(),
        ],
    );

    ensure_state_dir(&state_dir).unwrap();
    let held_merge_lock = StateLock::try_exclusive(&state_dir.join("merge.lock")).unwrap();
    let mut child = ChildGuard::new(
        tasks_cmd(&repo, &home)
            .args(["merge", "1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn tasks merge 1"),
    );

    // Wait until Phase 1 finishes evaluating the valid destination branch
    // config and runs both SSH verifier steps before blocking on `merge.lock`.
    wait_until(
        Duration::from_secs(15),
        "Phase 1 destination config evaluation and signature verification",
        || {
            if let Some(status) = child.try_wait().expect("try_wait tasks merge 1") {
                panic!("tasks merge 1 exited early ({status}) while merge.lock was held");
            }
            fs::read_to_string(&verifier_log)
                .map(|s| s.lines().count() >= 2)
                .unwrap_or(false)
        },
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "topic/hooks", "task/mrg-1"]),
        before,
        "destination must not publish while merge.lock is held"
    );

    // Invalidate the unchecked-out destination's winning `core.hooksPath`
    // while `tasks merge 1` is waiting on `merge.lock`, then release the lock.
    fs::write(&dest_config, "[core]\n\thooksPath\n").unwrap();
    drop(held_merge_lock);

    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected rejection after lock wait:\nstdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stderr.contains("core.hooksPath requires a value"),
        "expected valueless core.hooksPath error, got:\n{stderr}"
    );
    assert_eq!(
        run_git(&repo, &["rev-parse", "topic/hooks", "task/mrg-1"]),
        before,
        "destination ref must not be published after hooksPath invalidation"
    );
}

#[test]
fn merge_lock_not_held_across_pre_and_post_merge_hooks() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Hook lock check", "--body", "b"]);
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
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Hooks unlocked", "--body", "b"]);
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

fn setup_diverged_pre_merge_hook_repo(
    tmp: &TempDir,
    title: &str,
    wt_name: &str,
    task_content: &str,
    main_file: &str,
    main_content: &str,
    hooks_dir_name: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    let (repo, home) = init_tasks_repo(tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", title, "--body", "b"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, tmp, wt_name, "task/mrg-1", "main");
    fs::write(wt.join("task.txt"), task_content).unwrap();
    run_git(&wt, &["add", "task.txt"]);
    run_git(&wt, &["commit", "-m", "task commit"]);

    // Diverge main so 3-way merge runs `pre-merge-commit`.
    fs::write(repo.join(main_file), main_content).unwrap();
    run_git(&repo, &["add", main_file]);
    run_git(&repo, &["commit", "-m", "main commit"]);

    let hooks_dir = home.join(hooks_dir_name);
    run_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    (repo, home, hooks_dir)
}

#[test]
fn concurrent_task_close_during_pre_merge_commit_fails_cas_without_overwriting() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, hooks_dir) = setup_diverged_pre_merge_hook_repo(
        &tmp,
        "Stale close",
        "wt-stale-close",
        "task\n",
        "main.txt",
        "main\n",
        "hooks-stale-close",
    );

    let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    let tasks_dir = repo.join("tasks");
    let task_file = tasks_dir.join("MRG-1 Stale close.md");
    let post_merge_marker = home.join("post-merge-should-not-run");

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

#[test]
fn concurrent_tasks_config_edit_during_pre_merge_commit_fails_cas_without_mutating_main() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, hooks_dir) = setup_diverged_pre_merge_hook_repo(
        &tmp,
        "Stale config",
        "wt-stale-cfg",
        "task\n",
        "main.txt",
        "main\n",
        "hooks-stale-cfg",
    );
    run_git(&repo, &["branch", "develop", "main"]);

    let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
    let tasks_dir = repo.join("tasks");
    let cfg_file = tasks_dir.join(".tasks.yml");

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

#[test]
fn concurrent_dest_branch_advance_during_pre_merge_commit_retries_cleanly() {
    let tmp = TempDir::new().unwrap();
    let (repo, home, hooks_dir) = setup_diverged_pre_merge_hook_repo(
        &tmp,
        "Dest moved",
        "wt-dest-moved",
        "from task\n",
        "main1.txt",
        "main 1\n",
        "hooks-dest-moved",
    );

    let once_marker = home.join("moved-once");
    let hook_count = home.join("hook-runs.log");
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

#[test]
fn hook_dirtied_ticket_during_pre_merge_commit_fails_as_stale_metadata_without_blocking() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Hook dirty draft", "--body", "b"]);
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

/// `[includeIf "onbranch:<dest>"]` `core.hooksPath` runs `pre-merge-commit`
/// and `commit-msg` for an unchecked-out destination branch while ignoring
/// caller-branch `[includeIf "onbranch:main"]` hooks.
#[test]
fn build_merge_commit_honors_onbranch_hooks_path() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["branch", "topic/onbranch", "main"]);

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Onbranch hooks",
            "--topic",
            "topic/onbranch",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(&repo, &tmp, "wt-task", "task/mrg-1", "topic/onbranch");
    fs::write(wt_task.join("task.txt"), "task\n").unwrap();
    run_git(&wt_task, &["add", "task.txt"]);
    run_git(&wt_task, &["commit", "-m", "task commit"]);

    // Advance `topic/onbranch` via a temporary worktree and remove it so
    // `topic/onbranch` is unchecked-out and diverged (forcing 3-way merge).
    let wt_adv = tmp.path().join("wt-adv");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            wt_adv.to_str().unwrap(),
            "topic/onbranch",
        ],
    );
    fs::write(wt_adv.join("dest.txt"), "dest\n").unwrap();
    run_git(&wt_adv, &["add", "dest.txt"]);
    run_git(&wt_adv, &["commit", "-m", "dest commit"]);
    run_git(&repo, &["worktree", "remove", wt_adv.to_str().unwrap()]);

    let dest_hooks = home.join("dest-onbranch-hooks");
    let caller_hooks = home.join("caller-main-hooks");
    let trace_file = home.join("onbranch-trace.log");
    let caller_marker = home.join("caller-hook-ran");

    write_hook(
        &dest_hooks,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\nset -e\necho dest-pre-merge >> '{}'\nprintf 'staged-by-onbranch\\n' > from-onbranch.txt\ngit add from-onbranch.txt\n",
            trace_file.display()
        ),
    );
    write_hook(
        &dest_hooks,
        "commit-msg",
        &format!(
            "#!/bin/sh\nset -e\necho dest-commit-msg >> '{}'\nprintf 'Onbranch-Hook: yes\\n' >> \"$1\"\n",
            trace_file.display()
        ),
    );
    write_hook(
        &caller_hooks,
        "pre-merge-commit",
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", caller_marker.display()),
    );

    let dest_inc = home.join("onbranch-dest.gitconfig");
    fs::write(
        &dest_inc,
        format!("[core]\n\thooksPath = {}\n", dest_hooks.display()),
    )
    .unwrap();
    let caller_inc = home.join("onbranch-main.gitconfig");
    fs::write(
        &caller_inc,
        format!("[core]\n\thooksPath = {}\n", caller_hooks.display()),
    )
    .unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.onbranch:topic/onbranch.path",
            dest_inc.to_str().unwrap(),
        ],
    );
    run_git(
        &repo,
        &[
            "config",
            "includeIf.onbranch:main.path",
            caller_inc.to_str().unwrap(),
        ],
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(
        !caller_marker.exists(),
        "caller branch onbranch:main hook must not run when merging into topic/onbranch"
    );
    let trace = fs::read_to_string(&trace_file).unwrap();
    assert_eq!(trace, "dest-pre-merge\ndest-commit-msg\n");

    let merge_msg = run_git(&repo, &["log", "-1", "--format=%B", "topic/onbranch"]);
    assert!(merge_msg.contains("Onbranch-Hook: yes"), "{merge_msg}");
    let staged = run_git(&repo, &["show", "topic/onbranch:from-onbranch.txt"]);
    assert_eq!(staged, "staged-by-onbranch\n");
}

/// Relative `core.hooksPath` configured via `[includeIf "onbranch:<dest>"]`
/// resolves against `int_open.work_dir` (the temporary integration checkout)
/// and runs with `int_open.work_dir` as its working directory.
#[test]
fn build_merge_commit_honors_onbranch_relative_hooks_dir() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["branch", "topic/relhooks", "main"]);

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Relative onbranch hooks",
            "--topic",
            "topic/relhooks",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(&repo, &tmp, "wt-rel-task", "task/mrg-1", "topic/relhooks");
    fs::write(wt_task.join("task.txt"), "task\n").unwrap();
    run_git(&wt_task, &["add", "task.txt"]);
    run_git(&wt_task, &["commit", "-m", "task commit"]);

    let pwd_log = home.join("rel-hook-pwd.txt");
    let wt_adv = tmp.path().join("wt-rel-adv");
    run_git(
        &repo,
        &[
            "worktree",
            "add",
            wt_adv.to_str().unwrap(),
            "topic/relhooks",
        ],
    );
    write_hook(
        &wt_adv.join(".githooks"),
        "pre-merge-commit",
        &format!("#!/bin/sh\nset -e\npwd > '{}'\n", pwd_log.display()),
    );
    run_git(&wt_adv, &["add", ".githooks/pre-merge-commit"]);
    run_git(&wt_adv, &["commit", "-m", "add relative hook"]);
    run_git(&repo, &["worktree", "remove", wt_adv.to_str().unwrap()]);

    let rel_inc = home.join("rel-hooks.gitconfig");
    fs::write(&rel_inc, "[core]\n\thooksPath = .githooks\n").unwrap();
    run_git(
        &repo,
        &[
            "config",
            "includeIf.onbranch:topic/relhooks.path",
            rel_inc.to_str().unwrap(),
        ],
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out}\nerr={err}");
    let hook_pwd = fs::read_to_string(&pwd_log).unwrap();
    assert_ne!(
        fs::canonicalize(hook_pwd.trim()).unwrap_or_else(|_| hook_pwd.trim().into()),
        fs::canonicalize(&repo).unwrap(),
        "relative hook must execute in the temporary integration worktree, not caller checkout"
    );
    assert!(
        hook_pwd.trim().contains("tasks-integrate-"),
        "expected hook pwd inside temporary integration worktree, got: {hook_pwd}"
    );
}

/// Destination linked worktree `config.worktree` sets `core.hooksPath`
/// for `pre-merge-commit`, `commit-msg`, and `post-merge`, while caller's
/// `main` worktree has a conflicting `config.worktree` `core.hooksPath`
/// that must NOT run.
#[test]
fn build_merge_commit_honors_dest_worktree_config_hooks() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    run_git(&repo, &["config", "extensions.worktreeConfig", "true"]);
    run_git(&repo, &["branch", "topic/wtcfg", "main"]);

    let wt_dest = tmp.path().join("wt-dest");
    run_git(
        &repo,
        &["worktree", "add", wt_dest.to_str().unwrap(), "topic/wtcfg"],
    );
    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &[
            "create",
            "Worktree config hooks",
            "--topic",
            "topic/wtcfg",
            "--body",
            "b",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(&repo, &tmp, "wt-task", "task/mrg-1", "topic/wtcfg");
    fs::write(wt_task.join("task.txt"), "task\n").unwrap();
    run_git(&wt_task, &["add", "task.txt"]);
    run_git(&wt_task, &["commit", "-m", "task commit"]);

    // Diverge destination so 3-way merge runs `build_merge_commit`.
    fs::write(wt_dest.join("dest.txt"), "dest\n").unwrap();
    run_git(&wt_dest, &["add", "dest.txt"]);
    run_git(&wt_dest, &["commit", "-m", "dest commit"]);

    let dest_hooks = home.join("dest-wt-hooks");
    let caller_hooks = home.join("caller-wt-hooks");
    let trace_file = home.join("wt-trace.log");
    let caller_marker = home.join("caller-wt-hook-ran");

    write_hook(
        &dest_hooks,
        "pre-merge-commit",
        &format!(
            "#!/bin/sh\nset -e\necho wt-pre-merge >> '{}'\n",
            trace_file.display()
        ),
    );
    write_hook(
        &dest_hooks,
        "commit-msg",
        &format!(
            "#!/bin/sh\nset -e\necho wt-commit-msg >> '{}'\nprintf 'Worktree-Config-Hook: yes\\n' >> \"$1\"\n",
            trace_file.display()
        ),
    );
    write_hook(
        &dest_hooks,
        "post-merge",
        &format!(
            "#!/bin/sh\nset -e\necho wt-post-merge >> '{}'\n",
            trace_file.display()
        ),
    );
    write_hook(
        &caller_hooks,
        "pre-merge-commit",
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", caller_marker.display()),
    );

    run_git(
        &wt_dest,
        &[
            "config",
            "--worktree",
            "core.hooksPath",
            dest_hooks.to_str().unwrap(),
        ],
    );
    run_git(
        &repo,
        &[
            "config",
            "--worktree",
            "core.hooksPath",
            caller_hooks.to_str().unwrap(),
        ],
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(
        !caller_marker.exists(),
        "caller config.worktree hooks must not run when destination is a different worktree"
    );
    assert_eq!(
        fs::read_to_string(&trace_file).unwrap(),
        "wt-pre-merge\nwt-commit-msg\nwt-post-merge\n"
    );
    let merge_msg = run_git(&repo, &["log", "-1", "--format=%B", "topic/wtcfg"]);
    assert!(
        merge_msg.contains("Worktree-Config-Hook: yes"),
        "{merge_msg}"
    );
}

/// Destination `config.worktree` with `core.sparseCheckout = true` (as set
/// by `git sparse-checkout init --cone`) still merges cleanly in the full
/// temporary integration worktree while running destination's worktree
/// `core.hooksPath` and preserving sparse omission on the destination.
#[test]
fn build_merge_commit_honors_dest_worktree_config_hooks_with_sparse_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    fs::create_dir_all(repo.join("keep")).unwrap();
    fs::create_dir_all(repo.join("omit")).unwrap();
    fs::write(repo.join("keep/base.txt"), "keep-base\n").unwrap();
    fs::write(repo.join("omit/base.txt"), "omit-base\n").unwrap();
    run_git(&repo, &["add", "keep/base.txt", "omit/base.txt"]);
    run_git(&repo, &["commit", "-m", "add sparse dirs"]);

    let (code, _, err) = invoke_cli(
        &repo,
        &home,
        &["create", "Sparse dest merge", "--body", "b"],
    );
    assert_eq!(code, 0, "{err}");

    let wt_task = add_task_worktree(&repo, &tmp, "wt-sparse-task", "task/mrg-1", "main");
    fs::write(wt_task.join("keep/task.txt"), "keep-task\n").unwrap();
    fs::write(wt_task.join("omit/task.txt"), "omit-task\n").unwrap();
    run_git(&wt_task, &["add", "keep/task.txt", "omit/task.txt"]);
    run_git(&wt_task, &["commit", "-m", "task sparse changes"]);

    // Enable worktree-scoped sparse checkout on `main` and diverge `main`.
    run_git(&repo, &["sparse-checkout", "init", "--cone"]);
    run_git(&repo, &["sparse-checkout", "set", "keep"]);
    assert!(repo.join("keep/base.txt").exists());
    assert!(!repo.join("omit/base.txt").exists());
    fs::write(repo.join("keep/main.txt"), "keep-main\n").unwrap();
    run_git(&repo, &["add", "keep/main.txt"]);
    run_git(&repo, &["commit", "-m", "main diverge"]);

    let hooks_dir = home.join("sparse-dest-hooks");
    let hook_marker = home.join("sparse-pre-merge-ran");
    write_hook(
        &hooks_dir,
        "pre-merge-commit",
        &format!("#!/bin/sh\nset -e\ntouch '{}'\n", hook_marker.display()),
    );
    run_git(
        &repo,
        &[
            "config",
            "--worktree",
            "core.hooksPath",
            hooks_dir.to_str().unwrap(),
        ],
    );

    let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "out={out}\nerr={err}");
    assert!(
        hook_marker.exists(),
        "destination config.worktree pre-merge-commit must run even with sparse-checkout"
    );
    assert!(repo.join("keep/task.txt").exists());
    assert!(
        !repo.join("omit/task.txt").exists(),
        "destination sparse checkout must keep omitted paths out of worktree"
    );
    assert_eq!(
        run_git(&repo, &["show", "main:omit/task.txt"]),
        "omit-task\n"
    );
}

#[test]
fn prospective_merge_phase1_hook_materializing_tasks_checkout_validates_cleanliness_before_publishing()
 {
    // 1. When a Phase 1 hook checks out `tasks/` and leaves uncommitted edits
    //    on the merging ticket without advancing `refs/heads/tasks`, Phase 2
    //    must detect the materialized checkout under `metadata_lock` and abort
    //    BEFORE publishing `main` (ADR-0009).
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo_with(&tmp, "MRG", None, false);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        assert!(!store.checked_out);
        let ticket_rel = "MRG-1 Prospective hook dirty.md";
        let ticket_body =
            b"# MRG-1: Prospective hook dirty\n\nStatus: open\n\n## Description\n\nInitial body.\n";
        store
            .commit_changes(
                &[(ticket_rel, ticket_body)],
                &[],
                "seed MRG-1",
                &test_sig_env(),
            )
            .unwrap();
        assert!(fs::symlink_metadata(repo.join("tasks")).is_err());

        let wt = add_task_worktree(&repo, &tmp, "wt-prosp-dirty", "task/mrg-1", "main");
        fs::write(wt.join("task.txt"), "task\n").unwrap();
        run_git(&wt, &["add", "task.txt"]);
        run_git(&wt, &["commit", "-m", "task commit"]);

        // Diverge main so Phase 1 executes a 3-way merge and runs `pre-merge-commit`.
        fs::write(repo.join("main.txt"), "main\n").unwrap();
        run_git(&repo, &["add", "main.txt"]);
        run_git(&repo, &["commit", "-m", "main commit"]);

        let before_main = run_git(&repo, &["rev-parse", "main"]).trim().to_owned();
        let before_tasks = run_git(&repo, &["rev-parse", "refs/heads/tasks"])
            .trim()
            .to_owned();

        let hooks_dir = home.join("hooks-prosp-dirty");
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
        );
        let tasks_dir = repo.join("tasks");
        let dirty_ticket = tasks_dir.join(ticket_rel);
        let exclude_path = repo.join(".git").join("info").join("exclude");
        write_hook(
            &hooks_dir,
            "pre-merge-commit",
            &format!(
                "#!/bin/sh\nset -e\nunset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE\nprintf '/tasks/\\n' >> '{}'\ngit -C '{}' worktree add '{}' tasks >/dev/null 2>&1\nprintf '\\nUncommitted hook edit\\n' >> '{}'\n",
                exclude_path.display(),
                repo.display(),
                tasks_dir.display(),
                dirty_ticket.display()
            ),
        );

        let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 1, "expected merge refusal; out={out}\nerr={err}");
        assert!(
            err.contains("uncommitted changes on selected paths"),
            "expected dirty tasks checkout error, got: {err}"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "main"]).trim(),
            before_main,
            "main must not be published when a Phase 1 hook dirties a newly checked-out ticket"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "refs/heads/tasks"]).trim(),
            before_tasks,
            "refs/heads/tasks must not be modified on stale/dirty metadata refusal"
        );
        assert!(
            fs::read_to_string(&dirty_ticket)
                .unwrap()
                .contains("Uncommitted hook edit"),
            "hook's uncommitted edit in tasks/ must be preserved"
        );
    }

    // 2. When a Phase 1 hook checks out `tasks/` cleanly (no uncommitted edits
    //    on the ticket), Phase 2 validates the materialized checkout, publishes
    //    `main`, and mirrors `Status: merged` cleanly to `tasks/`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_tasks_repo_with(&tmp, "MRG", None, false);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let ticket_rel = "MRG-1 Prospective hook clean.md";
        let ticket_body =
            b"# MRG-1: Prospective hook clean\n\nStatus: open\n\n## Description\n\nInitial body.\n";
        store
            .commit_changes(
                &[(ticket_rel, ticket_body)],
                &[],
                "seed MRG-1",
                &test_sig_env(),
            )
            .unwrap();
        assert!(fs::symlink_metadata(repo.join("tasks")).is_err());

        let wt = add_task_worktree(&repo, &tmp, "wt-prosp-clean", "task/mrg-1", "main");
        fs::write(wt.join("task.txt"), "task\n").unwrap();
        run_git(&wt, &["add", "task.txt"]);
        run_git(&wt, &["commit", "-m", "task commit"]);

        fs::write(repo.join("main.txt"), "main\n").unwrap();
        run_git(&repo, &["add", "main.txt"]);
        run_git(&repo, &["commit", "-m", "main commit"]);

        let hooks_dir = home.join("hooks-prosp-clean");
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
        );
        let tasks_dir = repo.join("tasks");
        let exclude_path = repo.join(".git").join("info").join("exclude");
        write_hook(
            &hooks_dir,
            "pre-merge-commit",
            &format!(
                "#!/bin/sh\nset -e\nunset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE\nprintf '/tasks/\\n' >> '{}'\ngit -C '{}' worktree add '{}' tasks >/dev/null 2>&1\n",
                exclude_path.display(),
                repo.display(),
                tasks_dir.display()
            ),
        );

        let (code, out, err) = invoke_cli(&repo, &home, &["merge", "1"]);
        assert_eq!(code, 0, "expected clean merge; out={out}\nerr={err}");
        assert!(
            fs::read_to_string(tasks_dir.join(ticket_rel))
                .unwrap()
                .contains("Status: merged"),
            "merged status must be mirrored into newly checked-out tasks/"
        );
        assert_eq!(
            run_git(&tasks_dir, &["status", "--porcelain"]).trim(),
            "",
            "newly checked-out tasks/ must be clean after merge status recording"
        );
    }
}
