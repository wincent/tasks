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
use tasks::terminal::Presentation;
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

fn init_store(repo_dir: &Path, home: &Path, prefix: &str) {
    let env = clean_env(home);
    let opened = open_fail_closed(repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, prefix, None, &test_sig_env(), true).unwrap();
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

    init_store(&repo_dir, tmp.path(), "PS");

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

    // Preflight failure (task lock busy) must NOT emit OSC 7501 on stdout or stderr.
    let opened =
        open_fail_closed(&repo_dir, &clean_env(tmp.path()), &OpenHooks::default()).unwrap();
    let lock_path = task_lock_path(&repo_state_dir(&opened.common_dir), "PS", 1);
    let busy = StateLock::try_exclusive(&lock_path).unwrap();
    let (code, out, err) = invoke(&repo_dir, &["run", "1"], tty_tmux());
    assert_eq!(code, 1);
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "preflight failure must not emit OSC 7501; out={out:?} err={err:?}"
    );
    drop(busy);

    // Install a mock `pi` that exits 17 so real binary runs past preflight and transitions
    // OSC 7501 `working` -> `error` strictly on stdout (never stderr).
    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let mock_pi = bin_dir.join("pi");
    fs::write(&mock_pi, "#!/bin/sh\nexit 17\n").unwrap();
    let mut perms = fs::metadata(&mock_pi).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_pi, perms).unwrap();
    let test_path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let no_gitconfig = tmp.path().join(".nonexistent-gitconfig");

    let run_split_tty = |argv: &[&str],
                         stdout_tty: bool,
                         stderr_tty: bool,
                         extra_env: &[(&str, &str)]|
     -> (i32, String, String) {
        use std::io::Read as _;
        use std::os::unix::io::FromRawFd as _;
        use std::process::Stdio;
        let open_pty = || -> (fs::File, fs::File) {
            let mut master: libc::c_int = -1;
            let mut slave: libc::c_int = -1;
            let mut ws = libc::winsize {
                ws_row: 24,
                ws_col: 120,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut ws,
                )
            };
            assert_eq!(rc, 0, "openpty failed");
            unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) }
        };

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tasks"));
        cmd.args(argv)
            .current_dir(&repo_dir)
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", &xdg)
            .env("PATH", &test_path)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &no_gitconfig)
            .env("TMUX", "/tmp/tmux-1000/default,1,0")
            .env("TERM", "xterm-256color")
            .env_remove("TASKS_TERMINAL_STATUS");
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }

        let (mut out_master, out_stdin_tty) = if stdout_tty {
            let (m, s) = open_pty();
            let s_in = s.try_clone().unwrap();
            cmd.stdout(Stdio::from(s));
            (Some(m), Some(s_in))
        } else {
            cmd.stdout(Stdio::piped());
            (None, None)
        };
        let mut err_master = if stderr_tty {
            let (m, s) = open_pty();
            cmd.stderr(Stdio::from(s));
            Some(m)
        } else {
            cmd.stderr(Stdio::piped());
            None
        };
        if let Some(s_in) = out_stdin_tty {
            cmd.stdin(Stdio::from(s_in));
        } else {
            cmd.stdin(Stdio::null());
        }

        let mut child = cmd.spawn().unwrap();
        drop(cmd);

        let out_pipe = child.stdout.take();
        let err_pipe = child.stderr.take();
        let out_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut m) = out_master {
                let _ = m.read_to_end(&mut buf);
            } else if let Some(mut p) = out_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });
        let err_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut m) = err_master {
                let _ = m.read_to_end(&mut buf);
            } else if let Some(mut p) = err_pipe {
                let _ = p.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        });
        let status = child.wait().unwrap();
        let out = out_thread.join().unwrap();
        let err = err_thread.join().unwrap();
        (status.code().unwrap_or(-1), out, err)
    };

    // 2a. stdout_is_tty=true, stderr_is_tty=false -> emits OSC 7501 on stdout ONLY!
    let (code, out, err) = run_split_tty(&["run", "1"], true, false, &[]);
    assert_eq!(code, 17, "err={err:?}");
    assert!(
        !err.contains("7501"),
        "OSC 7501 must never be written to stderr; err={err:?}"
    );
    assert!(
        out.contains("\x1bPtmux;\x1b\x1b]7501;state=working:") && out.contains("7501;state=error:"),
        "expected working+error OSC 7501 on stdout, got: {out:?}"
    );

    // 2b. stderr_is_tty=true, stdout_is_tty=false -> MUST NOT emit OSC 7501!
    let (code, out, err) = run_split_tty(&["run", "1"], false, true, &[]);
    assert_eq!(code, 17, "err={err:?}");
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "must not emit OSC 7501 when stdout is not a TTY; out={out:?} err={err:?}"
    );

    // 2c. `terminal.status: false` in config.yml suppresses OSC 7501.
    fs::write(xdg.join("tasks/config.yml"), "terminal:\n  status: false\n").unwrap();
    let (code, out, err) = run_split_tty(&["run", "1"], true, false, &[]);
    assert_eq!(code, 17);
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "terminal.status=false must disable OSC 7501; out={out:?} err={err:?}"
    );

    // 2d. `TASKS_TERMINAL_STATUS=on` overrides `terminal.status: false`!
    let (code, out, err) = run_split_tty(
        &["run", "1"],
        true,
        false,
        &[("TASKS_TERMINAL_STATUS", "on")],
    );
    assert_eq!(code, 17);
    assert!(!err.contains("7501"));
    assert!(
        out.contains("7501;state=working:") && out.contains("7501;state=error:"),
        "TASKS_TERMINAL_STATUS=on should override config on stdout; out={out:?}"
    );

    // 2e. `TASKS_TERMINAL_STATUS=off` overrides `terminal.status: true`!
    fs::write(xdg.join("tasks/config.yml"), "terminal:\n  status: true\n").unwrap();
    let (code, out, err) = run_split_tty(
        &["run", "1"],
        true,
        false,
        &[("TASKS_TERMINAL_STATUS", "off")],
    );
    assert_eq!(code, 17);
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "TASKS_TERMINAL_STATUS=off should override config; out={out:?} err={err:?}"
    );

    // 2f. `pi` does NOT emit OSC 7501 even when enabled.
    let (code, out, err) = run_split_tty(&["pi", "1"], true, false, &[]);
    assert_eq!(code, 17);
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "interactive pi must not emit OSC 7501; out={out:?} err={err:?}"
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

    init_store(&repo_dir, tmp.path(), "TOP");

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

    init_store(&repo_dir, tmp.path(), "ARC");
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

    // 5. Duplicate task numbers rejected cleanly without self-deadlock (usage exit code 2).
    let (code, _, err) = invoke(
        &repo_dir,
        &["archive", "1", "1"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 2);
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

    init_store(&repo_dir, tmp.path(), "SH");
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

    // `apply_cleanup` keeps the worktree because `tasks sh` holds the shared checkout-use lock.
    let cands = find_cleanup_candidates(&opened, &env, &store, Some(1)).unwrap();
    assert_eq!(cands.len(), 1);
    let mut cleanup_out = Vec::new();
    apply_cleanup(
        &repo_dir,
        &opened,
        &env,
        &store.config.prefix,
        Some(1),
        &test_sig_env(),
        &mut cleanup_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let cleanup_str = String::from_utf8(cleanup_out).unwrap();
    assert!(
        cleanup_str.contains("checkout is in use by tasks sh"),
        "expected checkout-use lock refusal, got: {cleanup_str}"
    );
    assert!(
        cleanup_str.contains("Keep branch task/sh-1")
            && cleanup_str.contains(": still checked out at"),
        "expected retained branch Keep line, got: {cleanup_str}"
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
    init_store(&repo_dir, &fake_home, "ST");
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

    init_store(&repo_dir, tmp.path(), "GO");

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
        (&["go", "42"][..], 2, "use `tasks run 42`"),
        (&["go", "GO-42"][..], 2, "use `tasks run 42`"),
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

    init_store(&repo_dir, tmp.path(), "LS");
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
        !out.contains(wt2_name),
        "task 2 without saved claim file must not fall back to worktree scanning in verbose output:\n{out}"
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
    init_store(&repo_dir, tmp.path(), "DEMO");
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
    init_store(&repo_dir, tmp.path(), "DEMO");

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

#[test]
fn test_help_trailing_option_validation_version_guard_and_hidden_help() {
    let tmp = TempDir::new().unwrap();
    let non_repo = tmp.path();

    // 1. Every command (all 25) rejects `--help --bogus` and `-h --bogus` with exit 2.
    for spec in tasks::cli::args::all_commands() {
        for help_flag in ["--help", "-h"] {
            let (code, out, err) = invoke(
                non_repo,
                &[spec.name, help_flag, "--bogus"],
                CliOpts::non_tty(tmp.path()),
            );
            assert_eq!(
                code, 2,
                "{} {help_flag} --bogus should exit 2 (out={out:?}, err={err:?})",
                spec.name
            );
            assert!(
                err.contains("unrecognized argument: --bogus"),
                "{} {help_flag} --bogus err={err:?}",
                spec.name
            );
            assert!(
                out.is_empty(),
                "{} {help_flag} --bogus should not print help to stdout: {out:?}",
                spec.name
            );
        }
    }

    // 2. Typo-corrected `lsti --help --bogus` fails with exit 2 and emits NO correction warning.
    let (code, out, err) = invoke(
        non_repo,
        &["lsti", "--help", "--bogus"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 2);
    assert!(out.is_empty(), "got stdout: {out:?}");
    assert!(err.contains("unrecognized argument: --bogus"), "got: {err}");
    assert!(
        !err.contains("warning: subcommand"),
        "must not emit autocorrect warning on parse failure: {err}"
    );

    // 3. Valid typo-corrected `lsti --help` warns and prints `list` help (exit 0).
    let (code, out, err) = invoke(non_repo, &["lsti", "--help"], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("warning: subcommand `lsti` does not exist; using `list` instead."),
        "got: {err}"
    );
    assert!(out.starts_with("Usage: tasks list "), "got: {out}");

    // 4. `clenaup --apply --help` prints help before auto-correct restriction check (matches Go).
    let (code, out, err) = invoke(
        non_repo,
        &["clenaup", "--apply", "--help"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("Usage: tasks cleanup "), "got: {out}");

    // 5. Top-level `--version` only dispatches when it is the sole argument.
    let (code, out, err) = invoke(non_repo, &["--version"], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert!(!out.trim().is_empty());

    for bad_ver in [&["--version", "extra"][..], &["--version", "--help"][..]] {
        let (code, out, err) = invoke(non_repo, bad_ver, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 2, "for {bad_ver:?}, got out={out:?}, err={err:?}");
        assert_eq!(err.trim(), "tasks: unknown command: --version");
        assert!(out.is_empty());
    }

    // 6. Hidden command `--help` / `-h` falls back to general help; `help __run-detached` exits 2.
    for help_flag in ["--help", "-h"] {
        let (code, out, err) = invoke(
            non_repo,
            &["__run-detached", help_flag],
            CliOpts::non_tty(tmp.path()),
        );
        assert_eq!(code, 0, "{err}");
        assert!(
            out.starts_with("Usage: tasks [COMMAND]\n"),
            "expected general help for __run-detached {help_flag}, got: {out}"
        );
        assert!(!out.contains("__run-detached"));
    }
    let (code, _, err) = invoke(
        non_repo,
        &["help", "__run-detached"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 2);
    assert_eq!(err.trim(), "tasks: unknown command: __run-detached");
}

#[test]
fn test_parse_time_validation_exit_code_2_before_repo_discovery_and_prefix_duplicates() {
    let tmp = TempDir::new().unwrap();
    let non_repo = tmp.path();

    // 1. Invalid ticket numbers exit 2 BEFORE repo discovery across all 14 numbered commands.
    let bad_numbers = [
        "0",
        "-1",
        "abc",
        "01",
        "+1",
        "9223372036854775808",
        "99999999999999999999",
    ];
    let numbered_cmds = [
        "archive",
        "unarchive",
        "close",
        "comment",
        "edit",
        "merge",
        "pi",
        "run",
        "sh",
        "show",
        "store",
        "tail",
        "worktree",
        "cleanup",
    ];
    for cmd in numbered_cmds {
        for bad in bad_numbers {
            let argv: Vec<&str> = if cmd == "sh" {
                vec![cmd, bad, "/bin/true"]
            } else {
                vec![cmd, bad]
            };
            let (code, _, err) = invoke(non_repo, &argv, CliOpts::non_tty(tmp.path()));
            assert_eq!(
                code, 2,
                "{argv:?} outside repo must exit 2 before open_repo, got err={err:?}"
            );
            assert!(
                err.contains("positive ticket number")
                    || err.contains("exceeds supported integer range"),
                "unexpected error for {argv:?}: {err}"
            );
        }
    }

    // Typo-corrected invalid number emits NO autocorrect warning.
    for argv in [
        &["sohw", "0"][..],
        &["arcihve", "-1"][..],
        &["taill", "abc"][..],
    ] {
        let (code, _, err) = invoke(non_repo, argv, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert!(
            !err.contains("warning: subcommand"),
            "must not warn before validation for {argv:?}: {err}"
        );
    }

    // 2. `--query` syntax & validation exit 2 BEFORE repo discovery for list, search, archive.
    for argv in [
        &["list", "--query", ""][..],
        &["list", "--query", "status:bogus"][..],
        &["search", "foo", "-q", "((("][..],
        &["archive", "--query", "updated:notadate"][..],
        &["lsti", "--query", "status:bogus"][..],
    ] {
        let (code, _, err) = invoke(non_repo, argv, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert!(
            !err.contains("warning: subcommand"),
            "must not warn before query validation for {argv:?}: {err}"
        );
    }

    // 3. Empty literal pattern `tasks search ""` exits 2 before repo discovery.
    let (code, _, err) = invoke(non_repo, &["search", ""], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 2);
    assert_eq!(
        err.trim(),
        "tasks: `tasks search` requires a nonempty literal title pattern (PATTERN)"
    );

    // 4. Task-reference titles in `tasks go` exit 2 before repo discovery.
    for (title, expected_substr) in [
        ("13", "use `tasks run 13` instead"),
        ("TASK-13", "use `tasks run 13` instead"),
        ("013", "use `tasks run 13` instead"),
        ("  13  ", "use `tasks run 13` instead"),
        (
            "0",
            "use `tasks run NUMBER` with a valid positive task number",
        ),
        (
            "TASK-0",
            "use `tasks run NUMBER` with a valid positive task number",
        ),
        (
            "99999999999999999999",
            "use `tasks run NUMBER` with a valid positive task number",
        ),
    ] {
        let (code, _, err) = invoke(non_repo, &["go", title], CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 2, "go {title:?}: {err}");
        assert!(
            err.contains(expected_substr),
            "go {title:?} expected {expected_substr:?}, got: {err}"
        );
    }

    // 5. Empty command for `sh` and empty `--worktree` across sh/merge/pi/run exit 2 before repo discovery.
    for argv in [&["sh", "1", ""][..], &["sh", "1", "--", ""][..]] {
        let (code, _, err) = invoke(non_repo, argv, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(err.trim(), "tasks: command must not be empty");
    }
    for argv in [
        &["sh", "--worktree=", "1", "/bin/pwd"][..],
        &["merge", "--worktree="][..],
        &["pi", "1", "--worktree="][..],
        &["run", "1", "--worktree="][..],
    ] {
        let (code, _, err) = invoke(non_repo, argv, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(err.trim(), "tasks: --worktree requires a nonempty path");
    }

    // 6. `run` multi-task validation exits 2 before repo discovery.
    let (code, _, err) = invoke(
        non_repo,
        &["run", "1", "2", "--no-merge"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 2);
    assert!(
        err.contains("--no-merge cannot be used with multiple task numbers"),
        "got: {err}"
    );
    for argv in [
        &["run", "1", "2", "--worktree", "/tmp/wt"][..],
        &["run", "1", "2", "--parallel", "--worktree", "/tmp/wt"][..],
    ] {
        let (code, _, err) = invoke(non_repo, argv, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(
            err.trim(),
            "tasks: --worktree cannot be used with multiple task numbers"
        );
    }

    // 7. Inside an initialized repo: wrong prefix and duplicate numbers exit 2 across all numbered commands.
    let repo_dir = init_basic_repo(&tmp);
    init_store(&repo_dir, tmp.path(), "DEMO");
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "First open task", "--body", "Body"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Second closed task", "--body", "Body"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke(
        &repo_dir,
        &["close", "2", "--body", "Done"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    for cmd in numbered_cmds {
        let argv: Vec<&str> = if cmd == "sh" {
            vec![cmd, "OTHER-1", "/bin/true"]
        } else {
            vec![cmd, "OTHER-1"]
        };
        let (code, _, err) = invoke(&repo_dir, &argv, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(
            err.trim(),
            "tasks: unexpected task prefix OTHER; use DEMO-1 or 1",
            "wrong prefix wording for {argv:?}"
        );
    }

    for argv in [
        &["archive", "1", "1"][..],
        &["archive", "DEMO-1", "1"][..],
        &["unarchive", "1", "1"][..],
        &["run", "1", "1"][..],
        &["run", "1", "1", "--parallel"][..],
        &["run", "1", "1", "--background"][..],
        &["run", "1", "1", "--parallel", "--background"][..],
        &["run", "DEMO-1", "1"][..],
    ] {
        let (code, _, err) = invoke(&repo_dir, argv, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 2, "{argv:?}: {err}");
        assert_eq!(err.trim(), "tasks: duplicate task number: DEMO-1");
    }

    // 8. Single-task `run 1 --parallel --worktree <p>` is allowed (does NOT fail with cannot-combine).
    let (code, _, err) = invoke(
        &repo_dir,
        &["run", "1", "--parallel", "--worktree", "/nonexistent/wt"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_ne!(
        code, 2,
        "single-task run --parallel --worktree must not be a usage error: {err}"
    );
    assert!(
        !err.contains("cannot combine --parallel with --worktree"),
        "got: {err}"
    );

    // 9. Empty `--status ""` and `list ""` normalize to omitted/default.
    let (code, out_pos, err) = invoke(&repo_dir, &["list", ""], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert!(
        out_pos.contains("DEMO-1\topen\tFirst open task"),
        "{out_pos}"
    );
    assert!(
        !out_pos.contains("DEMO-2"),
        "default list hides closed: {out_pos}"
    );

    let (code, out_opt, err) = invoke(
        &repo_dir,
        &["list", "--status", ""],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(out_opt, out_pos);

    let (code, out_search, err) = invoke(
        &repo_dir,
        &["search", "task", "--status", ""],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert!(out_search.contains("DEMO-1"), "{out_search}");
    assert!(
        out_search.contains("DEMO-2\tclosed\tSecond closed task"),
        "search --status '' should default to all statuses: {out_search}"
    );

    let (code, _, err) = invoke(
        &repo_dir,
        &["list", "", "--status", ""],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 2);
    assert!(
        err.contains("positional status and --status are mutually exclusive"),
        "got: {err}"
    );
}

#[test]
fn test_autocorrected_archive_confirmation_guard_piped_and_pty() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);
    init_store(&repo_dir, tmp.path(), "ARC");

    for title in ["Task One", "Task Two", "Task Three"] {
        let (code, _, err) = invoke(
            &repo_dir,
            &["create", title, "--body", "Body"],
            CliOpts::non_tty(tmp.path()),
        );
        assert_eq!(code, 0, "{err}");
    }

    // 1. Piped `tasks arcihve 1` refuses without a terminal and leaves task 1 unarchived.
    let (code, out, err) = invoke(&repo_dir, &["arcihve", "1"], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 1);
    assert!(out.is_empty(), "got stdout: {out:?}");
    assert!(
        err.contains("warning: subcommand `arcihve` does not exist; using `archive` instead."),
        "got: {err}"
    );
    assert!(
        err.contains("tasks: confirmation requires a terminal; use `tasks archive` explicitly"),
        "got: {err}"
    );
    let (_, list_out, _) = invoke(&repo_dir, &["list"], CliOpts::non_tty(tmp.path()));
    assert!(list_out.contains("ARC-1"), "ARC-1 must remain unarchived");

    // 2. Wrong prefix on autocorrected `arcihve OTHER-1` exits 2 before terminal check.
    let (code, _, err) = invoke(
        &repo_dir,
        &["arcihve", "OTHER-1"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 2);
    assert!(
        err.contains("tasks: unexpected task prefix OTHER; use ARC-1 or 1"),
        "got: {err}"
    );

    // 3. TTY `tasks arcihve 1` cancelled with "no\n" prints prompt & cancel, leaves ARC-1 unarchived.
    let mut tty_no = CliOpts::non_tty(tmp.path());
    tty_no.stdin_is_tty = true;
    tty_no.stdout_is_tty = true;
    tty_no.stdin_data = Some(b"no\n");
    let (code, out, err) = invoke(&repo_dir, &["arcihve", "1"], tty_no);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("Archive ARC-1? Type yes to confirm: "),
        "got: {out}"
    );
    assert!(
        out.contains("Archive cancelled; no changes made."),
        "got: {out}"
    );
    let (_, list_out, _) = invoke(&repo_dir, &["list"], CliOpts::non_tty(tmp.path()));
    assert!(list_out.contains("ARC-1"), "ARC-1 must remain unarchived");

    // 4. Real PTY test of `tasks arcihve 1` with "yes\n" archives ARC-1.
    let (pty_code, pty_out) = run_in_pty(&repo_dir, tmp.path(), &["arcihve", "1"], b"yes\n");
    assert_eq!(pty_code, 0, "real PTY arcihve 1 failed:\n{pty_out}");
    assert!(
        pty_out.contains("Archive ARC-1? Type yes to confirm:"),
        "got: {pty_out}"
    );
    let (_, list_out, _) = invoke(&repo_dir, &["list"], CliOpts::non_tty(tmp.path()));
    assert!(
        !list_out.contains("ARC-1"),
        "ARC-1 should now be archived: {list_out}"
    );

    // 5. TTY `tasks arcihve 2 3` lists both IDs in the confirmation prompt.
    let mut tty_yes = CliOpts::non_tty(tmp.path());
    tty_yes.stdin_is_tty = true;
    tty_yes.stdout_is_tty = true;
    tty_yes.stdin_data = Some(b"yes\n");
    let (code, out, err) = invoke(&repo_dir, &["arcihve", "2", "3"], tty_yes);
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("Archive ARC-2, ARC-3? Type yes to confirm: "),
        "got: {out}"
    );
    let (_, list_out, _) = invoke(&repo_dir, &["list"], CliOpts::non_tty(tmp.path()));
    assert!(
        list_out.trim().is_empty(),
        "all 3 tasks should be archived: {list_out}"
    );
}

#[test]
fn test_init_rejects_undocumented_flags_and_uninitialized_repo_guidance() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);

    // 1. Undocumented `--prefix` and `--default-target-branch` rejected with exit 2.
    for (flag, val) in [("--prefix", "FOO"), ("--default-target-branch", "develop")] {
        let (code, _, err) = invoke(
            &repo_dir,
            &["init", flag, val],
            CliOpts::non_tty(tmp.path()),
        );
        assert_eq!(code, 2, "init {flag} {val}: {err}");
        assert_eq!(err.trim(), format!("tasks: unrecognized argument: {flag}"));
    }

    // 2. Uninitialized repo emits Go's full manual fetch/orphan-branch guidance on init, list, show, check.
    for argv in [&["init"][..], &["list"][..], &["show"][..], &["check"][..]] {
        let (code, _, err) = invoke(&repo_dir, argv, CliOpts::non_tty(tmp.path()));
        assert_eq!(code, 1, "{argv:?}: {err}");
        assert!(
            err.contains("local refs/heads/tasks is missing; task initialization never probes or fetches remotes"),
            "{argv:?} got: {err}"
        );
        assert!(
            err.contains("git fetch REMOTE refs/heads/tasks:refs/heads/tasks"),
            "{argv:?} got: {err}"
        );
        assert!(
            err.contains("git update-ref refs/heads/tasks \"$commit\" \"\""),
            "{argv:?} got: {err}"
        );
        assert!(
            !err.contains("--prefix"),
            "{argv:?} must not contain stale --prefix hint: {err}"
        );
    }
}

#[test]
fn test_piped_vs_pty_stderr_sanitization_and_stdout_write_error_propagation() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_basic_repo(&tmp);
    init_store(&repo_dir, tmp.path(), "IO");
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Sample task", "--body", "Body"],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    // 1. Piped stderr preserves raw escape sequences; PTY stderr strips them.
    let ansi_cmd = "\x1b[31mbadcmd\x1b[0m";
    let ansi_flag = "--\x1b[31mbogus\x1b[0m";

    let (code, _, piped_err) = invoke(&repo_dir, &[ansi_cmd], CliOpts::non_tty(tmp.path()));
    assert_eq!(code, 2);
    assert_eq!(
        piped_err,
        format!("tasks: unknown command: {ansi_cmd}\n"),
        "piped stderr must preserve raw bytes"
    );

    let tty_stderr_opts = || {
        let mut o = CliOpts::non_tty(tmp.path());
        o.stderr_is_tty = true;
        o
    };
    let (code, _, tty_err) = invoke(&repo_dir, &[ansi_cmd], tty_stderr_opts());
    assert_eq!(code, 2);
    assert_eq!(
        tty_err, "tasks: unknown command: badcmd\n",
        "TTY stderr must strip escape sequences"
    );

    let (code, _, piped_flag_err) = invoke(
        &repo_dir,
        &["list", ansi_flag],
        CliOpts::non_tty(tmp.path()),
    );
    assert_eq!(code, 2);
    assert_eq!(
        piped_flag_err,
        format!("tasks: unrecognized argument: {ansi_flag}\n")
    );

    let (code, _, tty_flag_err) = invoke(&repo_dir, &["list", ansi_flag], tty_stderr_opts());
    assert_eq!(code, 2);
    assert_eq!(tty_flag_err, "tasks: unrecognized argument: --bogus\n");

    // Verify real binary piped vs real PTY stderr sanitization as well.
    let bin = env!("CARGO_BIN_EXE_tasks");
    let piped_out = Command::new(bin)
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .arg(ansi_cmd)
        .output()
        .expect("spawn tasks");
    assert_eq!(piped_out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&piped_out.stderr),
        format!("tasks: unknown command: {ansi_cmd}\n")
    );
    let (pty_code, pty_output) = run_in_pty(&repo_dir, tmp.path(), &[ansi_cmd], b"");
    assert_eq!(pty_code, 2);
    assert!(
        pty_output.contains("tasks: unknown command: badcmd"),
        "PTY output should strip ANSI from command name: {pty_output:?}"
    );
    assert!(
        !pty_output.contains("\x1b[31m"),
        "PTY output must not contain raw red SGR escape: {pty_output:?}"
    );

    // 2. Stdout write error propagation (BrokenPipe & ENOSPC) across version, help, config, show, list, etc.
    struct FailingWriter(std::io::ErrorKind);
    impl std::io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(self.0, "simulated stdout failure"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::new(
                self.0,
                "simulated stdout flush failure",
            ))
        }
    }

    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(xdg.join("tasks")).unwrap();
    fs::write(
        xdg.join("tasks/config.yml"),
        "models:\n  aliases:\n    fast: openai/gpt-4o\n",
    )
    .unwrap();

    for argv in [
        &["--version"][..],
        &["version"][..],
        &["--help"][..],
        &["help"][..],
        &["list", "--help"][..],
        &["__run-detached", "--help"][..],
        &["config"][..],
        &["show", "1"][..],
        &["list"][..],
        &["search", "Sample"][..],
        &["check"][..],
        &["status"][..],
        &["init"][..],
        &[][..],
    ] {
        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::WriteZero,
        ] {
            let mut stdin = Cursor::new(Vec::<u8>::new());
            let mut stdout = FailingWriter(kind);
            let mut stderr = Vec::<u8>::new();
            let mut ctx = CliContext {
                cwd: repo_dir.clone(),
                env: clean_env(tmp.path()),
                sig_env: test_sig_env(),
                xdg_config_home: Some(xdg.clone()),
                stdin_is_tty: false,
                stdout_is_tty: false,
                stderr_is_tty: false,
                stdout_columns: 0,
                stderr_columns: 0,
                tmux: None,
                term: Some("xterm-256color".to_string()),
                no_color: None,
                terminal_status_env: None,
                stdin: Some(&mut stdin),
                stdout: &mut stdout,
                stderr: &mut stderr,
            };
            let args: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            let code = run_cli(&args, &mut ctx);
            let err_str = String::from_utf8_lossy(&stderr);
            assert_eq!(
                code, 1,
                "{argv:?} ({kind:?}) must propagate stdout write error as exit 1, got err={err_str:?}"
            );
            assert!(
                err_str.contains("tasks:") && err_str.contains("simulated stdout"),
                "{argv:?} ({kind:?}) expected stdout error on stderr, got: {err_str:?}"
            );
        }
    }

    // 3. Real compiled binary with closed stdout pipe returns exit 1 with broken pipe on stderr.
    for argv in [&["--version"][..], &["--help"][..], &["show", "1"][..]] {
        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // Close read end immediately so any write to the write end fails with EPIPE.
        unsafe { libc::close(fds[0]) };
        let write_file = unsafe {
            use std::os::fd::FromRawFd;
            std::fs::File::from_raw_fd(fds[1])
        };
        let out = Command::new(bin)
            .current_dir(&repo_dir)
            .env("HOME", tmp.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(argv)
            .stdout(std::process::Stdio::from(write_file))
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("spawn tasks with closed stdout pipe");
        let err_str = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "binary {argv:?} with closed stdout pipe should exit 1, stderr={err_str:?}"
        );
        assert!(
            err_str.to_ascii_lowercase().contains("broken pipe"),
            "binary {argv:?} expected broken pipe on stderr, got: {err_str:?}"
        );
    }
}

fn run_in_pty(cwd: &Path, home: &Path, args: &[&str], stdin_bytes: &[u8]) -> (i32, String) {
    use std::io::{Read as _, Write as _};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::process::Stdio;

    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");

    let mut master_file = unsafe { fs::File::from_raw_fd(master) };
    let slave_file = unsafe { fs::File::from_raw_fd(slave) };
    let slave_in = slave_file.try_clone().unwrap();
    let slave_out = slave_file.try_clone().unwrap();
    let slave_err = slave_file;

    let mut child = Command::new(env!("CARGO_BIN_EXE_tasks"))
        .current_dir(cwd)
        .env("HOME", home)
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args(args)
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_err))
        .spawn()
        .expect("spawn tasks in PTY");

    if !stdin_bytes.is_empty() {
        let mut writer = master_file.try_clone().unwrap();
        let data = stdin_bytes.to_vec();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let _ = writer.write_all(&data);
            let _ = writer.flush();
        });
    }

    // Set nonblocking on master or read until EOF once child closes slave.
    let mut output = Vec::new();
    let mut buf = [0u8; 4096];
    let _ = master_file.as_raw_fd();
    loop {
        match master_file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => output.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let status = child.wait().expect("wait PTY child");
    (
        status.code().unwrap_or(1),
        String::from_utf8_lossy(&output).into_owned(),
    )
}
