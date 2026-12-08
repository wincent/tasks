#![deny(unsafe_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tasks::cli::workflow::{TaskSessionRecord, read_task_session, write_task_session};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::inspect::{
    ExpectedWorktreePaths, describe_changes, read_head, remove_worktree_with_cwd,
    status_and_index_audit,
};
use tasks::state::repo_state_dir;
use tasks::store::TaskStore;
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Merge Test")
        .env("GIT_AUTHOR_EMAIL", "merge@example.com")
        .env("GIT_COMMITTER_NAME", "Merge Test")
        .env("GIT_COMMITTER_EMAIL", "merge@example.com")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn clean_env(home: &Path) -> DiscoveryEnv {
    DiscoveryEnv {
        home: Some(home.to_path_buf()),
        xdg_config_home: Some(home.join(".config")),
        git_config_global: Some(PathBuf::from("/dev/null")),
        git_config_nosystem: true,
        ..Default::default()
    }
}

fn test_sig_env() -> SignatureEnv {
    SignatureEnv {
        author_name: Some("Merge Test".to_string()),
        author_email: Some("merge@example.com".to_string()),
        committer_name: Some("Merge Test".to_string()),
        committer_email: Some("merge@example.com".to_string()),
        ..Default::default()
    }
}

fn init_repo_with_tasks(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let home = fs::canonicalize(tmp.path()).unwrap();
    let repo = home.join("repo");
    fs::create_dir(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.name", "Merge Test"]);
    run_git(&repo, &["config", "user.email", "merge@example.com"]);
    fs::write(repo.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-m", "initial"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, "MRG", None, &test_sig_env(), true).unwrap();
    (repo, home)
}

fn invoke(cwd: &Path, home: &Path, argv: &[&str]) -> (i32, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let args: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
    let mut ctx = CliContext {
        cwd: cwd.to_path_buf(),
        env: clean_env(home),
        sig_env: test_sig_env(),
        xdg_config_home: Some(home.join(".config")),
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
    let code = run_cli(&args, &mut ctx);
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

fn add_task_worktree(repo: &Path, tmp: &TempDir, name: &str, branch: &str, base: &str) -> PathBuf {
    run_git(repo, &["branch", branch, base]);
    let wt = fs::canonicalize(tmp.path()).unwrap().join(name);
    run_git(repo, &["worktree", "add", wt.to_str().unwrap(), branch]);
    wt
}

fn write_hook(hooks_dir: &Path, name: &str, body: &str) -> PathBuf {
    fs::create_dir_all(hooks_dir).unwrap();
    let p = hooks_dir.join(name);
    fs::write(&p, body).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[test]
fn test_auto_removal_safety_cwd_submodule_nested_git_nested_worktree_and_discard_ignored() {
    // 1. Clean checkout with gitignored build files IS removed (discard_ignored = true).
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
        fs::write(repo.join(".gitignore"), "target/\n*.tmp\n").unwrap();
        run_git(&repo, &["add", ".gitignore"]);
        run_git(&repo, &["commit", "-m", "add gitignore"]);

        let (code, _, err) = invoke(&repo, &home, &["create", "Clean ignored", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-1", "task/mrg-1", "main");
        fs::write(wt.join("feat.txt"), "ok\n").unwrap();
        run_git(&wt, &["add", "feat.txt"]);
        run_git(&wt, &["commit", "-m", "feat"]);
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

    // 2. Cwd inside checkout refuses removal and prints `Kept checkout <path>: ...`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
        let (code, _, err) = invoke(&repo, &home, &["create", "Cwd inside", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-cwd", "task/mrg-1", "main");
        fs::write(wt.join("a.txt"), "hello\n").unwrap();
        run_git(&wt, &["add", "a.txt"]);
        run_git(&wt, &["commit", "-m", "a"]);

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

    // 3. Submodule (gitlink in index) refuses auto-removal and prints `Kept checkout`.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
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

    // 4. Nested `.git` repository inside a gitignored directory refuses removal!
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
        fs::write(repo.join(".gitignore"), "ignored-dir/\n").unwrap();
        run_git(&repo, &["add", ".gitignore"]);
        run_git(&repo, &["commit", "-m", "ignore dir"]);

        let (code, _, err) = invoke(&repo, &home, &["create", "Nested git", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-nested-git", "task/mrg-1", "main");
        fs::write(wt.join("c.txt"), "c\n").unwrap();
        run_git(&wt, &["add", "c.txt"]);
        run_git(&wt, &["commit", "-m", "c"]);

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

    // 5. Nested registered worktree inside checkout refuses removal!
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
        fs::write(repo.join(".gitignore"), "inner-wt/\n").unwrap();
        run_git(&repo, &["add", ".gitignore"]);
        run_git(&repo, &["commit", "-m", "ignore inner-wt"]);

        let (code, _, err) = invoke(&repo, &home, &["create", "Nested wt", "--body", "b"]);
        assert_eq!(code, 0, "{err}");
        let wt = add_task_worktree(&repo, &tmp, "wt-outer", "task/mrg-1", "main");
        fs::write(wt.join("d.txt"), "d\n").unwrap();
        run_git(&wt, &["add", "d.txt"]);
        run_git(&wt, &["commit", "-m", "d"]);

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
}

#[test]
fn test_all_four_merge_hooks_streaming_abort_and_post_merge_semantics() {
    // 1. Happy path: all 4 hooks fire in order on a 3-way merge; `pre-merge-commit` stages a file
    //    into the index tree; `prepare-commit-msg` receives `Merge MRG-1: Hooked merge\n` + `merge`
    //    and edits `MERGE_MSG`; `commit-msg` appends trailer; `post-merge` streams stdout+stderr
    //    to stderr and warns without failing exit code on non-zero exit!
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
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

    // 2. Non-zero `pre-merge-commit` and `commit-msg` abort merge and mark task blocked.
    for failing_hook in ["pre-merge-commit", "commit-msg"] {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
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

    // 3. `post-merge` must NOT run when `dest_checkout.is_none()` (unchecked-out topic)
    //    and must NOT run when `already_ancestor` is true!
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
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

        // Now rerun `tasks merge 1` on already-merged main task (checked out in repo):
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

    // 4. Non-regular `MERGE_MSG` (symlink replaced by `prepare-commit-msg`) is rejected fail-closed.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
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
fn test_preflight_assume_unchanged_merge_ff_off_bogus_reserved_topic_and_messages() {
    // 1. `assume-unchanged` on task checkout is rejected and marks blocked.
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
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
        let (repo, home) = init_repo_with_tasks(&tmp);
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
        let (repo, home) = init_repo_with_tasks(&tmp);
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
fn test_dirty_tasks_preflight_before_publish_and_post_publish_metadata_error_wrapping() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo_with_tasks(&tmp);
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
fn test_already_ancestor_dirty_checkout_and_clear_stale_claim_reason() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo_with_tasks(&tmp);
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
fn test_crash_recovery_staged_only_destination_and_untracked_dir_trailing_slash() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo_with_tasks(&tmp);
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
fn test_mid_run_topic_change_aborts_auto_merge_and_no_change_close_uses_run_result_heading() {
    let bin = env!("CARGO_BIN_EXE_tasks");

    // 1. Mid-run `Topic:` change aborts auto-merge before mutating old target branch `main`!
    {
        let tmp = TempDir::new().unwrap();
        let (repo, home) = init_repo_with_tasks(&tmp);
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
        fs::write(
            &mock_pi,
            format!(
                r#"#!/bin/sh
set -e
# Commit work in the task worktree (find it from .agent-worktrees)
wt=$(ls -d '{repo}/.agent-worktrees/mrg-1-'* | head -n 1)
printf 'work\n' > "$wt/work.txt"
git -C "$wt" add work.txt
git -C "$wt" -c user.name=Pi -c user.email=pi@example.com commit -m "pi work" >/dev/null
# Mutate Topic: mid-run on refs/heads/tasks
python3 -c '
p = "{task_file}"
s = open(p).read().replace("Status: active\n", "Status: active\nTopic: topic/new\n")
open(p, "w").write(s)
'
git -C '{tasks_dir}' add .
git -C '{tasks_dir}' -c user.name=Pi -c user.email=pi@example.com commit -m "retarget topic" >/dev/null
printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Implemented."}}]}}}}\n'
"#,
                repo = repo.display(),
                task_file = task_file.display(),
                tasks_dir = tasks_dir.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&mock_pi, fs::Permissions::from_mode(0o755)).unwrap();

        let path_env = format!(
            "{}:{}",
            mock_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = Command::new(bin)
            .args(["run", "1"])
            .current_dir(&repo)
            .env("PATH", path_env)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Merge Test")
            .env("GIT_AUTHOR_EMAIL", "merge@example.com")
            .env("GIT_COMMITTER_NAME", "Merge Test")
            .env("GIT_COMMITTER_EMAIL", "merge@example.com")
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
        let (repo, home) = init_repo_with_tasks(&tmp);
        let (code, _, err) = invoke(&repo, &home, &["create", "No changes", "--body", "b"]);
        assert_eq!(code, 0, "{err}");

        let mock_bin = home.join("mock-bin");
        fs::create_dir(&mock_bin).unwrap();
        let mock_pi = mock_bin.join("pi");
        fs::write(
            &mock_pi,
            "#!/bin/sh\nprintf '{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Already satisfied.\"}]}}\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&mock_pi, fs::Permissions::from_mode(0o755)).unwrap();

        let path_env = format!(
            "{}:{}",
            mock_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = Command::new(bin)
            .args(["run", "1"])
            .current_dir(&repo)
            .env("PATH", path_env)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Merge Test")
            .env("GIT_AUTHOR_EMAIL", "merge@example.com")
            .env("GIT_COMMITTER_NAME", "Merge Test")
            .env("GIT_COMMITTER_EMAIL", "merge@example.com")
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
fn test_primary_checkout_and_foreign_worktree_merge_handling() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo_with_tasks(&tmp);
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
fn test_merge_preflight_invalid_status_rejects_before_mutating_main() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo_with_tasks(&tmp);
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
fn test_three_way_merge_hook_untracked_file_blocks_publication_and_keeps_scratch_checkout() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo_with_tasks(&tmp);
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
fn test_merge_failure_surfaces_secondary_session_and_blocked_status_errors() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_repo_with_tasks(&tmp);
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
