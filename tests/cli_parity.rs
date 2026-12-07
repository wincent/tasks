use std::fs;
use std::io::Cursor;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tasks::cli::workflow::{
    TaskSessionRecord, apply_cleanup, build_status_report, checkout_use_lock_path,
    ensure_task_worktree, find_cleanup_candidates, merge_task, prepare_pi_session,
    run_hook_if_present, task_lock_path, watch_status_loop_with_status,
};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::inspect::{read_head, reference_exact};
use tasks::state::{StateLock, repo_state_dir};
use tasks::store::TaskStore;
use tasks::terminal::ProgramStatus;
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn clean_env(home: &Path) -> DiscoveryEnv {
    DiscoveryEnv {
        home: Some(home.to_path_buf()),
        git_config_nosystem: true,
        ..Default::default()
    }
}

fn test_sig_env() -> SignatureEnv {
    SignatureEnv {
        author_name: Some("Tester".into()),
        author_email: Some("tester@example.invalid".into()),
        committer_name: Some("Tester".into()),
        committer_email: Some("tester@example.invalid".into()),
        fallback_unix_secs: 1_700_000_000,
        ..Default::default()
    }
}

struct CliOpts<'a> {
    home: &'a Path,
    xdg: Option<&'a Path>,
    stdin_is_tty: bool,
    stdout_is_tty: bool,
    stderr_is_tty: bool,
    tmux: Option<&'a str>,
    term: Option<&'a str>,
    terminal_status_env: Option<&'a str>,
    stdin_data: Option<&'a [u8]>,
}

impl<'a> CliOpts<'a> {
    fn non_tty(home: &'a Path) -> Self {
        Self {
            home,
            xdg: None,
            stdin_is_tty: false,
            stdout_is_tty: false,
            stderr_is_tty: false,
            tmux: None,
            term: None,
            terminal_status_env: None,
            stdin_data: None,
        }
    }
}

fn invoke(cwd: &Path, args: &[&str], opts: CliOpts<'_>) -> (i32, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut cursor = opts.stdin_data.map(Cursor::new);
    let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut ctx = CliContext {
        cwd: cwd.to_path_buf(),
        env: clean_env(opts.home),
        sig_env: test_sig_env(),
        xdg_config_home: opts.xdg.map(Path::to_path_buf),
        stdin_is_tty: opts.stdin_is_tty,
        stdout_is_tty: opts.stdout_is_tty,
        stderr_is_tty: opts.stderr_is_tty,
        stdout_columns: 0,
        stderr_columns: 0,
        tmux: opts.tmux.map(str::to_owned),
        term: opts.term.map(str::to_owned),
        no_color: None,
        terminal_status_env: opts.terminal_status_env.map(str::to_owned),
        stdin: cursor.as_mut().map(|c| c as &mut dyn std::io::Read),
        stdout: &mut out,
        stderr: &mut err,
    };
    let code = run_cli(&argv, &mut ctx);
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

fn init_basic_repo(tmp: &TempDir) -> PathBuf {
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);
    repo_dir
}

#[test]
fn test_init_on_empty_orphan_tasks_branch_without_tasks_yml() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);

    // Exact docs/usage/getting-started.md recipe: empty root commit on orphan refs/heads/tasks.
    let empty_tree = Command::new("git")
        .current_dir(&repo_dir)
        .args(["hash-object", "-w", "-t", "tree", "--stdin"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(empty_tree.status.success());
    let tree_oid = String::from_utf8(empty_tree.stdout)
        .unwrap()
        .trim()
        .to_owned();
    let commit_oid = run_git(
        &repo_dir,
        &[
            "commit-tree",
            &tree_oid,
            "-m",
            "chore: initialize task store",
        ],
    )
    .trim()
    .to_owned();
    run_git(
        &repo_dir,
        &["update-ref", "refs/heads/tasks", &commit_oid, ""],
    );

    // 1. `tasks init` succeeds without `--prefix` even though `.tasks.yml` is not yet committed.
    let (code, out, err) = invoke(&repo_dir, &["init"], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 0, "tasks init on empty orphan failed: {err}");
    assert_eq!(
        out.trim(),
        fs::canonicalize(repo_dir.join("tasks"))
            .unwrap()
            .display()
            .to_string(),
        "got: {out}"
    );
    assert!(repo_dir.join("tasks").is_dir());
    assert!(repo_dir.join("tasks/.git").is_file());

    // Primary repo stays clean because `/tasks/` was added to `.git/info/exclude`.
    assert!(
        run_git(&repo_dir, &["status", "--porcelain"])
            .trim()
            .is_empty(),
        "primary worktree should ignore /tasks/"
    );

    // 2. Running `tasks init` again is idempotent.
    let (code, _, err) = invoke(&repo_dir, &["init"], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 0, "second tasks init failed: {err}");

    // 3. Committing `tasks/.tasks.yml` enables normal task creation and listing.
    fs::write(repo_dir.join("tasks/.tasks.yml"), "prefix: DEMO\n").unwrap();
    run_git(&repo_dir.join("tasks"), &["add", ".tasks.yml"]);
    run_git(
        &repo_dir.join("tasks"),
        &["commit", "-m", "chore: configure tasks"],
    );
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "First task", "--body", "Body"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "create failed: {err}");
    let (code, out, _) = invoke(&repo_dir, &["list"], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 0);
    assert!(out.contains("DEMO-1\topen\tFirst task"), "got: {out}");

    // 4. Non-orphan `refs/heads/tasks` without `.tasks.yml` is rejected by `tasks init`.
    let bad_tmp = TempDir::new().unwrap();
    let bad_repo = init_basic_repo(&bad_tmp);
    run_git(&bad_repo, &["branch", "tasks", "main"]);
    let (code, _, err) = invoke(&bad_repo, &["init"], CliOpts::non_tty(bad_tmp.path()));
    assert_eq!(code, 1);
    assert!(
        err.contains("orphan"),
        "expected orphan history rejection, got: {err}"
    );
    assert!(!bad_repo.join("tasks").exists());
}

#[test]
fn test_program_status_config_gating_and_command_selection() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);
    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(xdg.join("tasks")).unwrap();

    let (code, _, err) = invoke(
        &repo_dir,
        &["init", "--prefix", "PS"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    let tty_tmux = || CliOpts {
        home: tmp.path(),
        xdg: Some(&xdg),
        stdin_is_tty: true,
        stdout_is_tty: true,
        stderr_is_tty: true,
        tmux: Some("/tmp/tmux-502/default,1,0"),
        term: Some("xterm-256color"),
        terminal_status_env: None,
        stdin_data: None,
    };

    // 1. CRUD commands NEVER emit OSC 7501 even on TTY inside tmux.
    for cmd in [
        &["create", "CRUD task", "--body", "Details"][..],
        &["comment", "1", "--body", "Note"][..],
        &["edit", "1", "--title", "Renamed task"][..],
        &["close", "1", "--body", "Done"][..],
        &["archive", "1"][..],
        &["unarchive", "1"][..],
        &["list", "all"][..],
        &["status"][..],
    ] {
        let (code, out, err) = invoke(&repo_dir, cmd, tty_tmux());
        assert_eq!(code, 0, "{cmd:?} failed: {err}");
        assert!(
            !out.contains("7501") && !err.contains("7501"),
            "CRUD command {cmd:?} must not emit OSC 7501; out={out:?} err={err:?}"
        );
    }

    // 2. Foreground `run` / `go`: gated on stderr TTY, terminal.status, and TASKS_TERMINAL_STATUS.
    // Use invalid `TASKS_TERMINAL_STATUS` first: fails BEFORE creating a task in `go` and emits no OSC 7501!
    let mut bad_env_opts = tty_tmux();
    bad_env_opts.terminal_status_env = Some("maybe");
    let (code, _, err) = invoke(&repo_dir, &["go", "Should not commit"], bad_env_opts);
    assert_eq!(code, 1);
    assert!(
        err.contains("TASKS_TERMINAL_STATUS"),
        "expected TASKS_TERMINAL_STATUS error, got: {err}"
    );
    assert!(
        !err.contains("7501"),
        "must not emit OSC 7501 on config error"
    );
    let (_, list_out, _) = invoke(&repo_dir, &["list", "all"], CliOpts::non_tty(tmp.path()));
    assert!(
        !list_out.contains("Should not commit"),
        "go must not commit when TASKS_TERMINAL_STATUS is invalid"
    );

    // Point PATH / task lock so foreground `run 1` fails cleanly after starting ProgramStatus.
    let opened =
        open_fail_closed(&repo_dir, &clean_env(tmp.path()), &OpenHooks::default()).unwrap();
    let lock_path = task_lock_path(&repo_state_dir(&opened.common_dir), "PS", 1);
    let _busy = StateLock::try_exclusive(&lock_path).unwrap();

    // 2a. stderr_is_tty=true, stdout_is_tty=false -> emits OSC 7501 on stderr!
    let mut stderr_only_tty = tty_tmux();
    stderr_only_tty.stdout_is_tty = false;
    stderr_only_tty.stderr_is_tty = true;
    let (code, out, err) = invoke(&repo_dir, &["run", "1"], stderr_only_tty);
    assert_eq!(code, 1);
    assert!(!out.contains("7501"));
    assert!(
        err.contains("\x1bPtmux;\x1b\x1b]7501;state=working:") && err.contains("7501;state=error:"),
        "expected working+error OSC 7501 on stderr, got: {err:?}"
    );

    // 2b. stdout_is_tty=true, stderr_is_tty=false -> MUST NOT emit OSC 7501 on stderr!
    let mut stdout_only_tty = tty_tmux();
    stdout_only_tty.stdout_is_tty = true;
    stdout_only_tty.stderr_is_tty = false;
    let (code, out, err) = invoke(&repo_dir, &["run", "1"], stdout_only_tty);
    assert_eq!(code, 1);
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "must not emit OSC 7501 when stderr is not a TTY; err={err:?}"
    );

    // 2c. `terminal.status: false` in config.yml suppresses OSC 7501.
    fs::write(xdg.join("tasks/config.yml"), "terminal:\n  status: false\n").unwrap();
    let (code, _, err) = invoke(&repo_dir, &["run", "1"], tty_tmux());
    assert_eq!(code, 1);
    assert!(
        !err.contains("7501"),
        "terminal.status=false must disable OSC 7501; err={err:?}"
    );

    // 2d. `TASKS_TERMINAL_STATUS=on` overrides `terminal.status: false`!
    let mut env_on = tty_tmux();
    env_on.terminal_status_env = Some("on");
    let (code, _, err) = invoke(&repo_dir, &["run", "1"], env_on);
    assert_eq!(code, 1);
    assert!(
        err.contains("7501;state=working:") && err.contains("7501;state=error:"),
        "TASKS_TERMINAL_STATUS=on should override config; err={err:?}"
    );

    // 2e. `TASKS_TERMINAL_STATUS=off` overrides `terminal.status: true`!
    fs::write(xdg.join("tasks/config.yml"), "terminal:\n  status: true\n").unwrap();
    let mut env_off = tty_tmux();
    env_off.terminal_status_env = Some("off");
    let (code, _, err) = invoke(&repo_dir, &["run", "1"], env_off);
    assert_eq!(code, 1);
    assert!(
        !err.contains("7501"),
        "TASKS_TERMINAL_STATUS=off should override config; err={err:?}"
    );

    // 2f. `pi` does NOT emit OSC 7501 even when enabled.
    let (code, _, err) = invoke(&repo_dir, &["pi", "1"], tty_tmux());
    assert_eq!(code, 1);
    assert!(
        !err.contains("7501"),
        "interactive pi must not emit OSC 7501; err={err:?}"
    );

    // 3. `status --watch`: rejects invalid TASKS_TERMINAL_STATUS and emits OSC 7501 when active.
    let mut watch_bad = tty_tmux();
    watch_bad.terminal_status_env = Some("nope");
    let (code, _, err) = invoke(&repo_dir, &["status", "--watch"], watch_bad);
    assert_eq!(code, 1);
    assert!(err.contains("TASKS_TERMINAL_STATUS"), "got: {err}");

    // Hold run-1.lock to simulate a live running agent for watch status.
    let run_lock_path = repo_state_dir(&opened.common_dir).join("run-1.lock");
    let _live_run = StateLock::try_exclusive(&run_lock_path).unwrap();

    let mut watch_out = Vec::new();
    let mut status_err = Vec::new();
    let mut ps = ProgramStatus::new(true, "/tmp/tmux-1", "xterm-256color");
    watch_status_loop_with_status(
        &repo_dir,
        &clean_env(tmp.path()),
        &mut watch_out,
        Duration::from_millis(1),
        Some(1),
        Some((&mut ps, &mut status_err)),
    )
    .unwrap();
    let status_text = String::from_utf8_lossy(&status_err);
    // Task 1 has `_live_run` lock held so it is active -> watch emits working then clear on exit!
    assert!(
        status_text.contains("7501;state=working:") && status_text.contains("7501;state=clear:"),
        "watch_status_loop_with_status should emit working+clear; got: {status_text:?}"
    );
}

#[test]
fn test_ensure_task_worktree_deferred_topic_creation_and_rerun_after_merge() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = fs::canonicalize(init_basic_repo(&tmp)).unwrap();
    let env = clean_env(tmp.path());

    let (code, _, err) = invoke(
        &repo_dir,
        &["init", "--prefix", "TOP"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    // 1. Create a task targeting a not-yet-existing custom topic `feature/export`.
    let (code, _, err) = invoke(
        &repo_dir,
        &[
            "create",
            "Export CSV",
            "--topic",
            "feature/export",
            "--body",
            "Deferred topic creation.",
        ],
        CliOpts::non_tty(tmp.path()),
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
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Custom wt rerun", "--body", "Body"],
        CliOpts::non_tty(tmp.path()),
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

#[test]
fn test_archive_query_tty_prompt_and_numbered_task_locking() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);
    let env = clean_env(tmp.path());

    let (code, _, err) = invoke(
        &repo_dir,
        &["init", "--prefix", "ARC"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    for title in ["Task One", "Task Two", "Task Three"] {
        let (code, _, err) = invoke(
            &repo_dir,
            &["create", title, "--body", "Body"],
            CliOpts::non_tty(tmp.path()),
        );
        assert_eq!(code, 0, "{err}");
    }

    // 1. Non-TTY `archive --query` only previews and makes no changes.
    let (code, out, err) = invoke(
        &repo_dir,
        &["archive", "--query", "status:open"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Tasks to archive (3):"), "got: {out}");
    assert!(
        out.contains("No changes made; confirmation requires a terminal."),
        "got: {out}"
    );

    // 2. TTY `archive --query` with "no\n" cancels without archiving.
    let mut tty_no = CliOpts::non_tty(tmp.path());
    tty_no.stdin_is_tty = true;
    tty_no.stdout_is_tty = true;
    tty_no.stdin_data = Some(b"no\n");
    let (code, out, err) = invoke(&repo_dir, &["archive", "--query", "status:open"], tty_no);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Archive these tasks? Type yes to confirm: "));
    assert!(
        out.contains("Archive cancelled; no changes made."),
        "got: {out}"
    );

    // 3. Numbered `tasks archive 1 2` holds `<prefix>-<n>.lock`: if task 2 is locked, NEITHER is archived!
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let lock2 = StateLock::try_exclusive(&task_lock_path(&state_dir, "ARC", 2)).unwrap();
    let (code, _, err) = invoke(
        &repo_dir,
        &["archive", "1", "2"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 1);
    assert!(
        err.contains("ARC-2 already has a running agent or task operation"),
        "got: {err}"
    );
    let (_, list_out, _) = invoke(&repo_dir, &["list"], CliOpts::non_tty(tmp.path()));
    assert!(
        list_out.contains("ARC-1") && list_out.contains("ARC-2"),
        "neither task should be archived when one lock is held: {list_out}"
    );

    // 4. TTY `archive --query` with "yes\n" also respects `<prefix>-<n>.lock`!
    let mut tty_yes_locked = CliOpts::non_tty(tmp.path());
    tty_yes_locked.stdin_is_tty = true;
    tty_yes_locked.stdout_is_tty = true;
    tty_yes_locked.stdin_data = Some(b"yes\n");
    let (code, _, err) = invoke(
        &repo_dir,
        &["archive", "--query", "status:open"],
        tty_yes_locked,
    );
    assert_eq!(code, 1);
    assert!(
        err.contains("ARC-2 already has a running agent or task operation"),
        "got: {err}"
    );
    drop(lock2);

    // 5. Duplicate task numbers rejected cleanly without self-deadlock.
    let (code, _, err) = invoke(
        &repo_dir,
        &["archive", "1", "1"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 1);
    assert!(err.contains("duplicate task number"), "got: {err}");

    // 6. TTY `archive --query` with "yes\n" archives all matching tasks in a single commit.
    let mut tty_yes = CliOpts::non_tty(tmp.path());
    tty_yes.stdin_is_tty = true;
    tty_yes.stdout_is_tty = true;
    tty_yes.stdin_data = Some(b"yes\n");
    let (code, out, err) = invoke(&repo_dir, &["archive", "--query", "status:open"], tty_yes);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Archived 3 task(s)."), "got: {out}");
    let (_, list_out, _) = invoke(&repo_dir, &["list"], CliOpts::non_tty(tmp.path()));
    assert!(
        list_out.trim().is_empty(),
        "all 3 should be archived: {list_out}"
    );

    // 7. Query matching zero tasks prints message without prompting.
    let (code, out, err) = invoke(
        &repo_dir,
        &["archive", "--query", "status:open"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("No unarchived tasks match the query."),
        "got: {out}"
    );
}

#[test]
fn test_sh_propagates_exit_codes_verbatim_and_holds_shared_checkout_use_lock() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = fs::canonicalize(init_basic_repo(&tmp)).unwrap();
    let env = clean_env(tmp.path());

    let (code, _, err) = invoke(
        &repo_dir,
        &["init", "--prefix", "SH"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Shell task", "--body", "Body"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let task1 = store.read(1).unwrap();
    let _wt = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    // 1. Verbatim exit codes: non-zero exit (19), signal termination (128+SIGTERM), missing binary (127).
    let (code, _, _) = invoke(
        &repo_dir,
        &["sh", "1", "--", "/bin/sh", "-c", "exit 19"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 19);

    let (code, _, _) = invoke(
        &repo_dir,
        &["sh", "1", "--", "/bin/sh", "-c", "kill -TERM $$"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 128 + libc::SIGTERM);

    let (code, _, _) = invoke(
        &repo_dir,
        &["sh", "1", "--", "./definitely-missing-executable-xyz"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 127);

    // 2. `tasks sh` works while `sh-1.lock` is held by an agent.
    let task_lock = StateLock::try_exclusive(&task_lock_path(&state_dir, "SH", 1)).unwrap();
    let (code, _, err) = invoke(
        &repo_dir,
        &["sh", "1", "--", "/bin/sh", "-c", "exit 0"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "tasks sh should ignore sh-1.lock: {err}");
    drop(task_lock);

    // 3. `tasks sh` fails while exclusive `checkout-use-sh-1.lock` is held (cleanup in progress).
    let lease_path = checkout_use_lock_path(&state_dir, "SH-1");
    let excl = StateLock::try_exclusive(&lease_path).unwrap();
    let (code, _, err) = invoke(
        &repo_dir,
        &["sh", "1", "--", "/bin/sh", "-c", "exit 0"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 1);
    assert!(err.contains("checkout cleanup in progress"), "got: {err}");
    drop(excl);

    // 4. While `tasks sh` is running, a second `tasks sh` shares the lock AND `apply_cleanup` is blocked!
    let ready_file = tmp.path().join("sh-ready");
    let release_file = tmp.path().join("sh-release");
    let script = format!(
        "touch '{}'; while [ ! -f '{}' ]; do sleep 0.02; done",
        ready_file.display(),
        release_file.display()
    );
    let repo_clone = repo_dir.clone();
    let home_clone = tmp.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        invoke(
            &repo_clone,
            &["sh", "1", "--", "/bin/sh", "-c", &script],
            CliOpts::non_tty(&home_clone),
        )
    });

    for _ in 0..200 {
        if ready_file.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ready_file.exists(), "background tasks sh never started");

    // Concurrent `tasks sh` succeeds (shared lock).
    let (code2, _, err2) = invoke(
        &repo_dir,
        &["sh", "1", "--", "/bin/sh", "-c", "exit 0"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code2, 0, "concurrent tasks sh failed: {err2}");

    // `apply_cleanup` is blocked because `tasks sh` holds the shared checkout-use lock.
    let cands = find_cleanup_candidates(&opened, &env, &store, Some(1)).unwrap();
    assert_eq!(cands.len(), 1);
    let mut cleanup_out = Vec::new();
    let cleanup_err = apply_cleanup(
        &repo_dir,
        &opened,
        &env,
        &cands,
        &test_sig_env(),
        &mut cleanup_out,
    )
    .unwrap_err();
    assert!(
        cleanup_err.contains("checkout is in use by tasks sh"),
        "expected checkout-use lock refusal, got: {cleanup_err}"
    );

    fs::write(&release_file, b"go").unwrap();
    let (code1, _, err1) = handle.join().unwrap();
    assert_eq!(code1, 0, "first tasks sh failed: {err1}");
}

#[test]
fn test_run_hook_if_present_supports_symlinks_and_enoexec_sh_fallback() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);
    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let hooks_dir = repo_dir.join(".git/hooks");
    fs::create_dir_all(&hooks_dir).unwrap();

    // 1. Symlinked executable hook runs and receives args.
    let marker_sym = tmp.path().join("symlink-hook.out");
    let real_hook = tmp.path().join("real-post-merge.sh");
    fs::write(
        &real_hook,
        format!(
            "#!/bin/sh\nprintf '%s' \"$1\" > '{}'\n",
            marker_sym.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&real_hook, fs::Permissions::from_mode(0o755)).unwrap();
    let hook_link = hooks_dir.join("post-merge");
    symlink(&real_hook, &hook_link).unwrap();

    run_hook_if_present(&opened, &env, "post-merge", &["0"]).unwrap();
    assert_eq!(fs::read_to_string(&marker_sym).unwrap(), "0");
    fs::remove_file(&hook_link).unwrap();

    // 2. Dangling symlink hook is silently skipped.
    symlink(tmp.path().join("missing-hook-target"), &hook_link).unwrap();
    run_hook_if_present(&opened, &env, "post-merge", &["0"]).unwrap();
    fs::remove_file(&hook_link).unwrap();

    // 3. Executable hook script WITHOUT `#!` shebang falls back to `/bin/sh` on ENOEXEC!
    let marker_sh = tmp.path().join("enoexec-hook.out");
    fs::write(
        &hook_link,
        format!("printf 'ran:%s' \"$1\" > '{}'\n", marker_sh.display()),
    )
    .unwrap();
    fs::set_permissions(&hook_link, fs::Permissions::from_mode(0o755)).unwrap();
    run_hook_if_present(&opened, &env, "post-merge", &["0"]).unwrap();
    assert_eq!(fs::read_to_string(&marker_sh).unwrap(), "ran:0");

    // 4. Failing shebang-less hook still propagates failure.
    fs::write(&hook_link, "echo boom >&2\nexit 7\n").unwrap();
    let err = run_hook_if_present(&opened, &env, "post-merge", &["0"]).unwrap_err();
    assert!(err.contains("boom") && err.contains("exit 7"), "got: {err}");
}

#[test]
fn test_status_read_only_merge_probe_full_json_paths_and_metadata() {
    let tmp = TempDir::new().unwrap();
    let fake_home = fs::canonicalize(tmp.path()).unwrap();
    let repo_dir = fake_home.join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    let env = clean_env(&fake_home);
    let (code, _, err) = invoke(
        &repo_dir,
        &["init", "--prefix", "ST"],
        CliOpts::non_tty(&fake_home),
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Status check", "--body", "Body"],
        CliOpts::non_tty(&fake_home),
    );
    assert_eq!(code, 0, "{err}");

    // Remove state dir completely to prove `status` is strictly read-only!
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let _ = fs::remove_dir_all(&state_dir);
    assert!(!state_dir.exists());

    // 1. `build_status_report` and `tasks status --json` must NOT create `<common_dir>/tasks/` or `merge.lock`.
    let store = TaskStore::open(&opened, &env).unwrap();
    let report = build_status_report(&opened, &env, &store).unwrap();
    assert!(!report.merging);
    assert!(report.tasks.is_empty());
    assert!(
        !state_dir.exists(),
        "build_status_report must not create state directory"
    );

    let (code, out, err) = invoke(
        &repo_dir,
        &["status", "--json"],
        CliOpts::non_tty(&fake_home),
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        !state_dir.exists(),
        "tasks status --json must not create state dir"
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["merging"], false);

    // 2. When `merge.lock` IS held exclusively, `status --json` reports `merging: true`.
    let merge_lock = StateLock::try_exclusive(&state_dir.join("merge.lock")).unwrap();
    let (code, out, err) = invoke(
        &repo_dir,
        &["status", "--json"],
        CliOpts::non_tty(&fake_home),
    );
    assert_eq!(code, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["merging"], true);
    drop(merge_lock);

    // 3. Full metadata preservation + NO `~` abbreviation in `--json` vs `~` abbreviation in text output.
    let wt1 = ensure_task_worktree(
        &opened,
        &env,
        &store,
        &store.read(1).unwrap(),
        None,
        &test_sig_env(),
    )
    .unwrap();
    let wt1_canon = fs::canonicalize(&wt1).unwrap();
    let rec = prepare_pi_session(
        &state_dir,
        &repo_dir,
        &wt1_canon,
        "refs/heads/task/st-1",
        1,
        Some(&fake_home),
    )
    .unwrap();
    let claim = TaskSessionRecord {
        worktree: wt1_canon.to_string_lossy().into_owned(),
        branch: rec.branch.clone(),
        session_id: rec.session_id.clone(),
        session_file: rec.session_file.clone(),
        reason: "waiting on review".to_string(),
        pid: Some(42424),
        ..Default::default()
    };
    fs::write(
        state_dir.join("claim-1.json"),
        serde_json::to_vec(&claim).unwrap(),
    )
    .unwrap();

    // Hold `run-1.lock` to simulate live active run.
    let live_lock = StateLock::try_exclusive(&state_dir.join("run-1.lock")).unwrap();
    let (code, json_out, err) = invoke(
        &repo_dir,
        &["status", "--json"],
        CliOpts::non_tty(&fake_home),
    );
    assert_eq!(code, 0, "{err}");
    let v: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    let t0 = &v["tasks"][0];
    assert_eq!(t0["number"], 1);
    assert_eq!(t0["title"], "Status check");
    assert_eq!(t0["status"], "active");
    assert_eq!(t0["pid"], 42424);
    assert_eq!(t0["worktree"], wt1_canon.to_string_lossy().as_ref());
    assert_eq!(t0["session"], rec.session_file.as_str());
    assert_eq!(t0["reason"], "waiting on review");
    assert!(
        t0.get("id").is_none() && t0.get("activity").is_none(),
        "status --json must match Go taskActivity schema without extra id/activity fields: {json_out}"
    );
    assert!(
        !t0["worktree"].as_str().unwrap().starts_with("~/"),
        "status --json must not abbreviate ~ in worktree: {json_out}"
    );
    assert!(
        !t0["session"].as_str().unwrap().starts_with("~/"),
        "status --json must not abbreviate ~ in session: {json_out}"
    );

    // Human text output DOES abbreviate `$HOME` to `~/` and uses Go multi-line layout!
    let (code, text_out, err) = invoke(&repo_dir, &["status"], CliOpts::non_tty(&fake_home));
    assert_eq!(code, 0, "{err}");
    assert!(
        text_out.contains("ST-1  active (pid 42424)  Status check\n"),
        "got: {text_out}"
    );
    assert!(
        text_out.contains("  Checkout: ~/repo/.agent-worktrees/"),
        "got: {text_out}"
    );
    assert!(
        text_out.contains("  Session: ~/.pi/agent/sessions/"),
        "got: {text_out}"
    );
    assert!(
        text_out.contains("  waiting on review\n"),
        "got: {text_out}"
    );
    drop(live_lock);
}

#[test]
fn test_go_validates_topic_and_reference_title_before_commit() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);

    let (code, _, err) = invoke(
        &repo_dir,
        &["init", "--prefix", "GO"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    for (args, expected_code, expected_err) in [
        (
            &["go", "Valid title", "--topic", "bad..topic"][..],
            2,
            "--topic requires a local implementation branch name",
        ),
        (
            &["go", "Valid title", "--topic", "refs/heads/main"][..],
            2,
            "--topic requires a local implementation branch name",
        ),
        (
            &["go", "Valid title", "--topic", "task/go-1"][..],
            2,
            "reserved task/",
        ),
        (&["go", "42"][..], 1, "use `tasks run 42`"),
        (&["go", "GO-42"][..], 1, "use `tasks run 42`"),
    ] {
        let (code, _, err) = invoke(&repo_dir, args, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, expected_code, "expected failure for {args:?}");
        assert!(
            err.contains(expected_err),
            "for {args:?} expected {expected_err:?}, got: {err:?}"
        );
    }

    // Verify ZERO tasks were committed on `refs/heads/tasks`!
    let (code, out, err) = invoke(&repo_dir, &["list", "all"], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert!(
        out.trim().is_empty(),
        "failed `tasks go` validations must not commit tasks: {out}"
    );
}

#[test]
fn test_list_rejects_dual_status_and_verbose_includes_checkout_and_session() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = fs::canonicalize(init_basic_repo(&tmp)).unwrap();
    let env = clean_env(tmp.path());

    let (code, _, err) = invoke(
        &repo_dir,
        &["init", "--prefix", "LS"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "First", "--body", "Body"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Second", "--body", "Body"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    // 1. Passing both positional status and `--status` is rejected with exit code 2.
    let (code, _, err) = invoke(
        &repo_dir,
        &["list", "open", "--status", "done"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(
        code, 2,
        "expected usage error exit code 2, got {code}: {err}"
    );
    assert!(
        err.contains("mutually exclusive"),
        "expected mutual exclusion message, got: {err}"
    );

    // `search PATTERN --status open` still works!
    let (code, out, err) = invoke(
        &repo_dir,
        &["search", "First", "--status", "open"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("LS-1"));

    // 2. `--verbose` includes checkout and Pi session info in text and `--json`.
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    let wt1 = ensure_task_worktree(
        &opened,
        &env,
        &store,
        &store.read(1).unwrap(),
        None,
        &test_sig_env(),
    )
    .unwrap();
    let rec1 = prepare_pi_session(
        &state_dir,
        &repo_dir,
        &wt1,
        "refs/heads/task/ls-1",
        1,
        Some(tmp.path()),
    )
    .unwrap();
    // Task 2 has a worktree without a saved claim file.
    let wt2 = ensure_task_worktree(
        &opened,
        &env,
        &store,
        &store.read(2).unwrap(),
        None,
        &test_sig_env(),
    )
    .unwrap();

    let (code, out, err) = invoke(
        &repo_dir,
        &["list", "--verbose"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("  Worktree: .agent-worktrees/")
            && out.contains(&format!("; Pi session: {}", rec1.session_file)),
        "expected worktree and Pi session in verbose output, got:\n{out}"
    );
    let wt2_name = wt2.file_name().unwrap().to_str().unwrap();
    assert!(
        out.contains(&format!("  Worktree: .agent-worktrees/{wt2_name}")),
        "expected worktree fallback for task 2 in verbose output, got:\n{out}"
    );

    let (code, json_out, err) = invoke(
        &repo_dir,
        &["list", "--verbose", "--json"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let arr: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    let act0 = &arr[0]["activity"][0];
    assert!(
        act0["worktree"]
            .as_str()
            .unwrap()
            .starts_with(".agent-worktrees/")
    );
    assert_eq!(act0["session"], rec1.session_file.as_str());
    assert_eq!(act0["session_id"], rec1.session_id.as_deref().unwrap());
}

#[test]
fn test_non_utf8_argv_returns_clean_exit_1_without_panic() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let tmp = TempDir::new().unwrap();
    let bin = env!("CARGO_BIN_EXE_tasks");

    // Non-UTF-8 value for --body
    let out = Command::new(bin)
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("create")
        .arg("Valid Title")
        .arg("--body")
        .arg(OsStr::from_bytes(b"invalid \xff utf8"))
        .output()
        .expect("run tasks");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr, "tasks: task text must be UTF-8\n");
    assert!(out.stdout.is_empty());

    // Non-UTF-8 positional argument
    let out2 = Command::new(bin)
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg(OsStr::from_bytes(b"\xfe\xff"))
        .output()
        .expect("run tasks");
    assert_eq!(out2.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out2.stderr),
        "tasks: task text must be UTF-8\n"
    );
}

#[test]
fn test_body_file_supports_fifo_and_process_substitution_and_rejects_dir_and_oversized() {
    use std::io::Write as _;
    use std::os::unix::ffi::OsStrExt;

    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);
    let (init_code, _, init_err) = invoke(
        &repo_dir,
        &["init", "--prefix", "DEMO"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(init_code, 0, "{init_err}");
    let bin = env!("CARGO_BIN_EXE_tasks");

    // 1. Named pipe (FIFO) passed via --body-file succeeds.
    let fifo = tmp.path().join("task-body.fifo");
    let mut c_fifo = fifo.as_os_str().as_bytes().to_vec();
    c_fifo.push(0);
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr().cast(), 0o600) }, 0);
    let fifo_writer = fifo.clone();
    let writer = std::thread::spawn(move || {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .open(&fifo_writer)
            .unwrap();
        f.write_all(b"Description delivered via FIFO\n").unwrap();
    });
    let out = Command::new(bin)
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args(["create", "FIFO Task", "--body-file"])
        .arg(&fifo)
        .output()
        .expect("run tasks create --body-file fifo");
    writer.join().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "FIFO --body-file failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let show = Command::new(bin)
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["show", "1", "--raw"])
        .output()
        .expect("run tasks show");
    assert_eq!(show.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&show.stdout).contains("Description delivered via FIFO"),
        "expected FIFO body in task, got:\n{}",
        String::from_utf8_lossy(&show.stdout)
    );

    // 2. Shell process substitution (<(...)) passed via --body-file succeeds.
    let ps_out = Command::new("bash")
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args([
            "-c",
            r#""$1" create "Proc Sub Task" --body-file <(printf 'From process substitution\n')"#,
            "bash",
            bin,
        ])
        .output()
        .expect("run bash process substitution");
    assert_eq!(
        ps_out.status.code(),
        Some(0),
        "process substitution --body-file failed: {}",
        String::from_utf8_lossy(&ps_out.stderr)
    );
    let show2 = Command::new(bin)
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["show", "2", "--raw"])
        .output()
        .expect("run tasks show 2");
    assert_eq!(show2.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&show2.stdout).contains("From process substitution"),
        "expected process substitution body in task, got:\n{}",
        String::from_utf8_lossy(&show2.stdout)
    );

    // 3. Directory passed to --body-file is rejected.
    let body_dir = tmp.path().join("body-dir");
    fs::create_dir(&body_dir).unwrap();
    let dir_out = Command::new(bin)
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["create", "Dir Task", "--body-file"])
        .arg(&body_dir)
        .output()
        .expect("run tasks create --body-file dir");
    assert_eq!(dir_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&dir_out.stderr)
            .to_ascii_lowercase()
            .contains("is a directory"),
        "expected directory error, got: {}",
        String::from_utf8_lossy(&dir_out.stderr)
    );

    // 4. --body-file exceeding 8 MiB is rejected with the byte limit.
    let huge_body = tmp.path().join("huge-body.txt");
    fs::write(&huge_body, vec![b'a'; (8 << 20) + 1]).unwrap();
    let huge_out = Command::new(bin)
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["create", "Huge Task", "--body-file"])
        .arg(&huge_body)
        .output()
        .expect("run tasks create --body-file huge");
    assert_eq!(huge_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&huge_out.stderr)
            .contains("file exceeds maximum size of 8388608 bytes"),
        "expected 8 MiB limit error, got: {}",
        String::from_utf8_lossy(&huge_out.stderr)
    );
}

#[test]
fn test_git_config_global_dev_null_isolates_global_config() {
    use tasks::discovery::load_system_and_global_records;

    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);
    let (init_code, _, init_err) = invoke(
        &repo_dir,
        &["init", "--prefix", "DEMO"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(init_code, 0, "{init_err}");

    // Place a real ~/.gitconfig in HOME so we verify /dev/null isolates it rather than falling back.
    fs::write(
        tmp.path().join(".gitconfig"),
        "[tasks-test]\n\tleaked = from-home\n",
    )
    .unwrap();

    for dev_null in ["/dev/null", "//dev/./null"] {
        let env = DiscoveryEnv {
            home: Some(tmp.path().to_path_buf()),
            git_config_nosystem: true,
            git_config_global: Some(PathBuf::from(dev_null)),
            ..Default::default()
        };
        let records = load_system_and_global_records(&env).unwrap();
        assert!(
            records.is_empty(),
            "expected empty global records for GIT_CONFIG_GLOBAL={dev_null}, got: {records:?}"
        );
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        assert!(
            !opened
                .effective_records
                .iter()
                .any(|r| r.key == "tasks-test.leaked"),
            "HOME/.gitconfig leaked despite GIT_CONFIG_GLOBAL={dev_null}"
        );
        assert!(
            opened
                .repo
                .config_snapshot()
                .string("tasks-test.leaked")
                .is_none(),
            "gix config snapshot leaked HOME/.gitconfig despite GIT_CONFIG_GLOBAL={dev_null}"
        );
    }

    // Real binary succeeds with GIT_CONFIG_GLOBAL=/dev/null.
    let out = Command::new(env!("CARGO_BIN_EXE_tasks"))
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["list"])
        .output()
        .expect("run tasks list with GIT_CONFIG_GLOBAL=/dev/null");
    assert_eq!(
        out.status.code(),
        Some(0),
        "tasks list failed with GIT_CONFIG_GLOBAL=/dev/null: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Explicit [include] path = /dev/null inside repo .git/config is still rejected.
    let cfg_path = repo_dir.join(".git/config");
    let mut cfg = fs::read_to_string(&cfg_path).unwrap();
    cfg.push_str("\n[include]\n\tpath = /dev/null\n");
    fs::write(&cfg_path, cfg).unwrap();
    let env = DiscoveryEnv {
        home: Some(tmp.path().to_path_buf()),
        git_config_nosystem: true,
        git_config_global: Some(PathBuf::from("/dev/null")),
        ..Default::default()
    };
    let err = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap_err();
    assert!(
        err.contains("non-regular"),
        "expected repo [include] /dev/null to remain rejected, got: {err}"
    );
}
