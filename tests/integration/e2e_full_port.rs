use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::fixtures::{CliOpts, clean_env, invoke_cli_with, run_git, test_sig_env};
use tempfile::TempDir;

fn invoke_cli(cwd: &Path, xdg: Option<&Path>, args: &[&str]) -> (i32, String, String) {
    invoke_cli_with(
        cwd,
        args,
        CliOpts {
            xdg,
            term: None,
            ..CliOpts::piped(cwd)
        },
    )
}

#[test]
fn test_end_to_end_cli_full_lifecycle() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    // 1. Typo suggestion (mutating command refused with suggestion; read-only autocorrects with warning)
    let (code, _, err) = invoke_cli(&repo_dir, None, &["mrege"]);
    assert_eq!(code, 2);
    assert!(err.contains("did you mean `merge`?"), "got: {err}");
    let (code, _, err) = invoke_cli(&repo_dir, None, &["lsti"]);
    assert_eq!(code, 1); // autocorrected to `list`, which fails because tasks isn't initialized yet
    assert!(
        err.contains("warning: subcommand `lsti` does not exist; using `list` instead."),
        "got: {err}"
    );

    // 2. Bootstrap orphan `refs/heads/tasks` with `.tasks.yml` and run `tasks init`
    let env = clean_env(tmp.path());
    let opened = tasks::discovery::open_fail_closed(
        &repo_dir,
        &env,
        &tasks::discovery::OpenHooks::default(),
    )
    .unwrap();
    let sig_env = test_sig_env();
    tasks::store::TaskStore::init(&opened, &env, "DEMO", None, &sig_env, false).unwrap();
    let state_dir = tasks::state::repo_state_dir(&opened.common_dir);
    drop(opened);
    let (code, out, err) = invoke_cli(&repo_dir, None, &["init"]);
    assert_eq!(code, 0, "init failed: {err}");
    assert!(out.contains("tasks"), "got: {out}");

    // 3. `tasks create` (with forward slash in title!)
    let (code, out, err) = invoke_cli(
        &repo_dir,
        None,
        &[
            "create",
            "Fix internal/git bug",
            "--body",
            "Repro steps here.",
        ],
    );
    assert_eq!(code, 0, "create failed: {err}");
    assert!(
        out.contains("DEMO-1 Fix internal\u{2215}git bug.md"),
        "got: {out}"
    );

    // 4. `tasks list` + `tasks list --json` + `tasks show` + `tasks search`
    let (code, out, _) = invoke_cli(&repo_dir, None, &["list"]);
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "DEMO-1\topen\tFix internal/git bug");

    let (code, out, _) = invoke_cli(&repo_dir, None, &["show", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("# DEMO-1: Fix internal/git bug") && out.contains("Repro steps here."));

    let (code, out, _) = invoke_cli(&repo_dir, None, &["search", "INTERNAL/GIT"]);
    assert_eq!(code, 0);
    assert!(out.contains("DEMO-1"));

    // 5. `tasks edit` (rename + update description)
    let (code, _, err) = invoke_cli(
        &repo_dir,
        None,
        &[
            "edit",
            "DEMO-1",
            "--title",
            "Port to Rust",
            "--body",
            "Updated details.",
        ],
    );
    assert_eq!(code, 0, "edit failed: {err}");
    let (code, out, _) = invoke_cli(&repo_dir, None, &["show", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("# DEMO-1: Port to Rust") && out.contains("Updated details."));

    // 6. `tasks comment`
    let (code, _, err) = invoke_cli(&repo_dir, None, &["comment", "1", "--body", "Looks good!"]);
    assert_eq!(code, 0, "comment failed: {err}");
    let (code, out, _) = invoke_cli(&repo_dir, None, &["show", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("## Comment (") && out.contains("Looks good!"));

    // 7. `tasks store` (save & list artifact)
    let art = tmp.path().join("bench.txt");
    fs::write(&art, "42ms\n").unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, None, &["store", "1", art.to_str().unwrap()]);
    assert_eq!(code, 0, "store failed: {err}");
    let (code, out, _) = invoke_cli(&repo_dir, None, &["store", "1"]);
    assert_eq!(code, 0);
    assert!(out.contains("storage/DEMO-1/bench.txt"), "got: {out}");

    // 8. Simulate work on task branch `refs/heads/task/demo-1`, merge via `tasks merge 1`, then `tasks cleanup --apply`!
    run_git(&repo_dir, &["branch", "task/demo-1", "main"]);
    let wt_dir = tmp.path().join("wt-demo-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_dir.to_str().unwrap(), "task/demo-1"],
    );
    fs::write(wt_dir.join("feature.rs"), "pub fn ok() {}\n").unwrap();
    run_git(&wt_dir, &["add", "feature.rs"]);
    run_git(&wt_dir, &["commit", "-m", "implement feature"]);

    let (code, out, err) = invoke_cli(&repo_dir, None, &["worktree", "1"]);
    assert_eq!(code, 0, "worktree failed: {err}");
    assert!(out.contains("wt-demo-1"), "got: {out}");

    let (code, _, err) = invoke_cli(
        &repo_dir,
        None,
        &["sh", "1", "--", "test", "-f", "feature.rs"],
    );
    assert_eq!(code, 0, "sh failed: {err}");

    // Wait for any sibling test's `fork()`->`execve()` window to close its
    // inherited `FD_CLOEXEC` copy of the lent shared `checkout-use` lock
    // before `merge` attempts its non-blocking exclusive worktree-removal lock.
    let lease_path = tasks::cli::workflow::checkout_use_lock_path(&state_dir, "DEMO-1");
    drop(
        tasks::state::StateLock::acquire_with_timeout(&lease_path, Duration::from_secs(2)).unwrap(),
    );

    let (code, out, err) = invoke_cli(&repo_dir, None, &["merge", "1"]);
    assert_eq!(code, 0, "merge failed: {err}");
    assert!(
        out.contains("DEMO-1 (Port to Rust) merged into local main."),
        "got: {out}"
    );
    assert!(
        repo_dir.join("feature.rs").exists(),
        "main checkout should have merged feature.rs"
    );
    assert!(
        !wt_dir.exists(),
        "clean task worktree should be removed after merge"
    );

    // Cleanup preview + apply removes the merged `task/demo-1` branch!
    let (code, out, err) = invoke_cli(&repo_dir, None, &["cleanup"]);
    assert_eq!(code, 0, "cleanup preview failed: {err}");
    assert!(
        out.contains("Would remove branch task/demo-1"),
        "got: {out}"
    );
    let (code, out, err) = invoke_cli(&repo_dir, None, &["cleanup", "--apply"]);
    assert_eq!(code, 0, "cleanup apply failed: {err}");
    assert!(out.contains("Removed branch task/demo-1"), "got: {out}");

    // 9. `tasks archive 1` & `tasks unarchive 1` & `tasks close` & `tasks check`
    let (code, _, err) = invoke_cli(&repo_dir, None, &["archive", "1"]);
    assert_eq!(code, 0, "archive failed: {err}");
    let (code, out, _) = invoke_cli(&repo_dir, None, &["list", "all"]);
    assert_eq!(code, 0);
    assert!(
        out.trim().is_empty(),
        "archived task must be hidden by default: {out}"
    );
    let (code, out, _) = invoke_cli(&repo_dir, None, &["list", "all", "--include-archived"]);
    assert_eq!(code, 0);
    assert!(out.contains("Port to Rust (archived)"), "got: {out}");

    let (code, _, err) = invoke_cli(&repo_dir, None, &["unarchive", "1"]);
    assert_eq!(code, 0, "unarchive failed: {err}");
    let (code, out, err) = invoke_cli(&repo_dir, None, &["check"]);
    assert_eq!(code, 0, "check failed: {err}");
    assert_eq!(out.trim(), "Checked 1 task(s): OK");

    // 10. `tasks config` with XDG_CONFIG_HOME
    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(xdg.join("tasks")).unwrap();
    fs::write(xdg.join("tasks/config.yml"), "terminal:\n  status: false\n").unwrap();
    let (code, out, err) = invoke_cli(&repo_dir, Some(&xdg), &["config"]);
    assert_eq!(code, 0, "config failed: {err}");
    assert_eq!(out, "terminal:\n  status: false\n");
}
