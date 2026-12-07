use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tasks::cli::workflow::task_lock_path;
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::state::{StateLock, repo_state_dir};
use tasks::store::TaskStore;
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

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

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_repo_with_tasks(tmp: &TempDir, prefix: &str) -> PathBuf {
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
    fs::write(repo_dir.join("README.md"), "hello\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    let repo_dir = fs::canonicalize(&repo_dir).unwrap();
    let d_env = tasks::discovery::DiscoveryEnv {
        home: Some(tmp.path().to_path_buf()),
        ..tasks::discovery::DiscoveryEnv::default()
    };
    let opened = tasks::discovery::open_fail_closed(
        &repo_dir,
        &d_env,
        &tasks::discovery::OpenHooks::default(),
    )
    .unwrap();
    let sig_env = tasks::transactions::SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.invalid".to_string()),
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.invalid".to_string()),
        fallback_unix_secs: 1_700_000_000,
        ..Default::default()
    };
    tasks::store::TaskStore::init(&opened, &d_env, prefix, None, &sig_env, true).unwrap();
    drop(opened);
    repo_dir
}

#[derive(Clone, Copy)]
struct Opts<'a> {
    home: &'a Path,
    stdout_is_tty: bool,
    stderr_is_tty: bool,
    stdout_columns: usize,
    stderr_columns: usize,
    term: Option<&'a str>,
    no_color: Option<&'a str>,
}

impl<'a> Opts<'a> {
    fn piped(home: &'a Path) -> Self {
        Self {
            home,
            stdout_is_tty: false,
            stderr_is_tty: false,
            stdout_columns: 0,
            stderr_columns: 0,
            term: Some("xterm"),
            no_color: Some(""),
        }
    }

    fn styled(home: &'a Path) -> Self {
        Self {
            home,
            stdout_is_tty: true,
            stderr_is_tty: true,
            stdout_columns: 120,
            stderr_columns: 120,
            term: Some("xterm"),
            no_color: Some(""),
        }
    }

    fn no_color(home: &'a Path) -> Self {
        Self {
            no_color: Some("1"),
            ..Self::styled(home)
        }
    }

    fn dumb(home: &'a Path) -> Self {
        Self {
            term: Some("dumb"),
            ..Self::styled(home)
        }
    }
}

fn invoke(cwd: &Path, args: &[&str], opts: Opts<'_>) -> (i32, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut ctx = CliContext {
        cwd: cwd.to_path_buf(),
        env: clean_env(opts.home),
        sig_env: test_sig_env(),
        xdg_config_home: None,
        stdin_is_tty: opts.stdout_is_tty,
        stdout_is_tty: opts.stdout_is_tty,
        stderr_is_tty: opts.stderr_is_tty,
        stdout_columns: opts.stdout_columns,
        stderr_columns: opts.stderr_columns,
        tmux: None,
        term: opts.term.map(str::to_owned),
        no_color: opts.no_color.map(str::to_owned),
        terminal_status_env: None,
        stdin: None,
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

fn commit_status(repo_dir: &Path, home: &Path, number: usize, status: &str) {
    let env = clean_env(home);
    let opened = open_fail_closed(repo_dir, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();
    let task = store.read(number).unwrap();
    let updated = tasks::store::with_status(&task.content, status).unwrap();
    let rel = store.relative_path(&task);
    store
        .commit_changes(
            &[(&rel, updated.as_bytes())],
            &[],
            &format!("chore: set status {status}"),
            &test_sig_env(),
        )
        .unwrap();
}

#[test]
fn test_listing_search_and_bare_recent_tty_and_piped_presentation() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_repo_with_tasks(&tmp, "EXAMPLE");

    for (title, status) in [
        ("Open task", "open"),
        ("Active task", "active"),
        ("Blocked task", "blocked"),
        ("Done task", "done"),
        ("Merged task", "merged"),
        ("Closed task", "closed"),
    ] {
        let (code, _, err) = invoke(
            &repo_dir,
            &["create", title, "--body", "details"],
            Opts::piped(tmp.path()),
        );
        assert_eq!(code, 0, "{err}");
        let n = match status {
            "open" => 1,
            "active" => 2,
            "blocked" => 3,
            "done" => 4,
            "merged" => 5,
            "closed" => 6,
            _ => unreachable!(),
        };
        if status != "open" {
            commit_status(&repo_dir, tmp.path(), n, status);
        }
    }

    // Archive task 6 (closed).
    let (code, _, err) = invoke(&repo_dir, &["archive", "6"], Opts::piped(tmp.path()));
    assert_eq!(code, 0, "{err}");

    // Hold example-2.lock so task 2's effective status is genuinely `active`.
    let opened =
        open_fail_closed(&repo_dir, &clean_env(tmp.path()), &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let _active_lock = StateLock::try_exclusive(&task_lock_path(&state_dir, "EXAMPLE", 2)).unwrap();

    // Dirty task 1 in tasks worktree so `(M)` marker appears.
    let tasks_dir = repo_dir.join("tasks");
    let task1_path = tasks_dir.join("EXAMPLE-1 Open task.md");
    let mut task1_text = fs::read_to_string(&task1_path).unwrap();
    task1_text.push_str("\nlocal edit\n");
    fs::write(&task1_path, task1_text).unwrap();

    // 1. Styled TTY `tasks list all --include-archived`.
    let (code, out, err) = invoke(
        &repo_dir,
        &["list", "all", "--include-archived"],
        Opts::styled(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert!(err.is_empty(), "{err}");
    let want_styled = concat!(
        "\x1b[4mEXAMPLE-1\x1b[0m  \x1b[32mopen\x1b[0m     \x1b[3mOpen task\x1b[0m (\x1b[31mM\x1b[0m)\n",
        "\x1b[4mEXAMPLE-2\x1b[0m  \x1b[36mactive\x1b[0m   \x1b[3mActive task\x1b[0m\n",
        "\x1b[4mEXAMPLE-3\x1b[0m  \x1b[33mblocked\x1b[0m  \x1b[3mBlocked task\x1b[0m\n",
        "\x1b[4mEXAMPLE-4\x1b[0m  \x1b[32mdone\x1b[0m     \x1b[3mDone task\x1b[0m\n",
        "\x1b[4mEXAMPLE-5\x1b[0m  \x1b[32mmerged\x1b[0m   \x1b[3mMerged task\x1b[0m\n",
        "\x1b[4mEXAMPLE-6\x1b[0m  \x1b[2mclosed\x1b[0m   \x1b[3mClosed task\x1b[0m \x1b[2m(archived)\x1b[0m\n",
    );
    assert_eq!(out, want_styled);

    // 2. NO_COLOR=1 and TERM=dumb TTY: aligned spaces, no ANSI escapes.
    let want_unstyled_tty = concat!(
        "EXAMPLE-1  open     Open task (M)\n",
        "EXAMPLE-2  active   Active task\n",
        "EXAMPLE-3  blocked  Blocked task\n",
        "EXAMPLE-4  done     Done task\n",
        "EXAMPLE-5  merged   Merged task\n",
        "EXAMPLE-6  closed   Closed task (archived)\n",
    );
    for opts in [Opts::no_color(tmp.path()), Opts::dumb(tmp.path())] {
        let (code, out, err) = invoke(&repo_dir, &["list", "all", "--include-archived"], opts);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, want_unstyled_tty);
    }

    // 3. Piped stdout: exact tab-separated plain output.
    let (code, out, err) = invoke(
        &repo_dir,
        &["list", "all", "--include-archived"],
        Opts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let want_piped = concat!(
        "EXAMPLE-1\topen\tOpen task (M)\n",
        "EXAMPLE-2\tactive\tActive task\n",
        "EXAMPLE-3\tblocked\tBlocked task\n",
        "EXAMPLE-4\tdone\tDone task\n",
        "EXAMPLE-5\tmerged\tMerged task\n",
        "EXAMPLE-6\tclosed\tClosed task (archived)\n",
    );
    assert_eq!(out, want_piped);

    // 4. `tasks search` styled TTY aligns to matched status width (`open` -> 2 spaces).
    let (code, out, err) = invoke(
        &repo_dir,
        &["search", "Open task"],
        Opts::styled(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "\x1b[4mEXAMPLE-1\x1b[0m  \x1b[32mopen\x1b[0m  \x1b[3mOpen task\x1b[0m (\x1b[31mM\x1b[0m)\n"
    );

    // 5. Bare `tasks` recent: bold heading, non-archived descending order, aligned TTY columns + help.
    let (code, out, err) = invoke(&repo_dir, &[], Opts::styled(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert!(err.is_empty(), "{err}");
    let want_recent_prefix = concat!(
        "\x1b[1mRecent tasks:\x1b[0m\n",
        "\x1b[4mEXAMPLE-5\x1b[0m  \x1b[32mmerged\x1b[0m   \x1b[3mMerged task\x1b[0m\n",
        "\x1b[4mEXAMPLE-4\x1b[0m  \x1b[32mdone\x1b[0m     \x1b[3mDone task\x1b[0m\n",
        "\x1b[4mEXAMPLE-3\x1b[0m  \x1b[33mblocked\x1b[0m  \x1b[3mBlocked task\x1b[0m\n",
        "\x1b[4mEXAMPLE-2\x1b[0m  \x1b[36mactive\x1b[0m   \x1b[3mActive task\x1b[0m\n",
        "\x1b[4mEXAMPLE-1\x1b[0m  \x1b[32mopen\x1b[0m     \x1b[3mOpen task\x1b[0m (\x1b[31mM\x1b[0m)\n\n",
    );
    assert!(
        out.starts_with(want_recent_prefix),
        "bare tasks styled:\n{out:?}\nwant prefix:\n{want_recent_prefix:?}"
    );
    assert!(out.contains("Usage: tasks"), "missing general help: {out}");

    // Bare `tasks` piped uses tab separators and plain heading.
    let (code, out, err) = invoke(&repo_dir, &[], Opts::piped(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert!(
        out.starts_with("Recent tasks:\nEXAMPLE-5\tmerged\tMerged task\n"),
        "bare tasks piped:\n{out:?}"
    );
}

#[test]
fn test_empty_state_hints_across_list_search_and_bare_recent() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_repo_with_tasks(&tmp, "HINT");

    // 1. Empty store bare `tasks` prints creation hint on stdout.
    let (code, out, err) = invoke(&repo_dir, &[], Opts::styled(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert!(err.is_empty(), "{err}");
    assert!(
        out.starts_with(
            "\x1b[1mRecent tasks:\x1b[0m\nNo tasks yet. Create one with: `tasks create \"Task title\"`\n\n"
        ),
        "got: {out:?}"
    );

    // 2. Empty store `tasks list` prints no uncompleted tasks hint on stderr.
    let (code, out, err) = invoke(&repo_dir, &["list"], Opts::piped(tmp.path()));
    assert_eq!(code, 0);
    assert!(out.is_empty());
    assert_eq!(
        err,
        "There are no uncompleted tasks.\nRun `tasks list done` or `tasks list merged` to see completed tasks.\n"
    );

    // 3. `tasks list done` when empty prints no hint.
    let (code, out, err) = invoke(&repo_dir, &["list", "done"], Opts::piped(tmp.path()));
    assert_eq!(code, 0);
    assert!(out.is_empty() && err.is_empty());

    // 4. `tasks search` / `tasks list --query` when empty prints filter hint on stderr.
    let (code, out, err) = invoke(&repo_dir, &["search", "missing"], Opts::piped(tmp.path()));
    assert_eq!(code, 0);
    assert!(out.is_empty());
    assert_eq!(err, "No tasks match the specified filters.\n");

    // 5. With active and blocked tasks but no open tasks, `list open` advises both.
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Running task", "--body", "details"],
        Opts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Stopped task", "--body", "details"],
        Opts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    commit_status(&repo_dir, tmp.path(), 1, "active");
    commit_status(&repo_dir, tmp.path(), 2, "active"); // without lock -> effective blocked!

    let opened =
        open_fail_closed(&repo_dir, &clean_env(tmp.path()), &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let _live = StateLock::try_exclusive(&task_lock_path(&state_dir, "HINT", 1)).unwrap();

    let (code, out, err) = invoke(&repo_dir, &["list", "open"], Opts::piped(tmp.path()));
    assert_eq!(code, 0);
    assert!(out.is_empty());
    assert_eq!(
        err,
        concat!(
            "There are no available open tasks.\n",
            "Run `tasks list active --verbose` to see active work.\n",
            "Run `tasks list blocked` to see tasks waiting for a decision or other input.\n",
        )
    );
}

#[test]
fn test_mutation_confirmations_tty_and_piped() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_repo_with_tasks(&tmp, "EXAMPLE");

    // Create: styled, NO_COLOR, dumb, piped.
    let (code, out, err) = invoke(
        &repo_dir,
        &["create", "Task title", "--body", "details"],
        Opts::styled(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert!(err.is_empty());
    assert_eq!(
        out,
        "✅ \x1b[1;32mCreated:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mTask title\x1b[0m\n"
    );

    let (code, out, err) = invoke(
        &repo_dir,
        &["create", "Task title", "--body", "details"],
        Opts::no_color(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "Created: EXAMPLE-2 Task title\n");

    let (code, out, err) = invoke(
        &repo_dir,
        &["create", "Task title", "--body", "details"],
        Opts::dumb(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "Created: EXAMPLE-3 Task title\n");

    let (code, out, err) = invoke(
        &repo_dir,
        &["create", "Scripted", "--body", "details"],
        Opts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let p = Path::new(out.trim_end_matches('\n'));
    assert!(p.is_absolute() && p.exists(), "got: {out:?}");

    // Edit unchanged -> ℹ️ Unchanged.
    let (code, out, err) = invoke(
        &repo_dir,
        &["edit", "1", "--title", "Task title"],
        Opts::styled(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "ℹ️ \x1b[1;36mUnchanged:\x1b[0m \x1b[4;36mEXAMPLE-1\x1b[0m \x1b[3;36mTask title\x1b[0m\n"
    );

    // Edit changed -> ✅ Edited.
    let (code, out, err) = invoke(
        &repo_dir,
        &["edit", "1", "--title", "Renamed title"],
        Opts::styled(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "✅ \x1b[1;32mEdited:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mRenamed title\x1b[0m\n"
    );

    // Comment, close, archive, unarchive.
    let (code, out, err) = invoke(
        &repo_dir,
        &["comment", "1", "--body", "note"],
        Opts::styled(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "✅ \x1b[1;32mCommented on:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mRenamed title\x1b[0m\n"
    );

    let (code, out, err) = invoke(
        &repo_dir,
        &["close", "1", "--body", "done"],
        Opts::styled(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "✅ \x1b[1;32mClosed:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mRenamed title\x1b[0m\n"
    );

    let (code, out, err) = invoke(&repo_dir, &["archive", "1"], Opts::styled(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "✅ \x1b[1;32mArchived:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mRenamed title\x1b[0m\n"
    );

    let (code, out, err) = invoke(&repo_dir, &["unarchive", "1"], Opts::styled(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "✅ \x1b[1;32mUnarchived:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mRenamed title\x1b[0m\n"
    );
}

#[test]
fn test_merge_headlines_destination_width_and_conflict_presentation() {
    // 1. Destination width ellipsizing matching Go TestMergeHeadlinesUseDestinationWidth.
    {
        let tmp = TempDir::new().unwrap();
        let repo_dir = init_repo_with_tasks(&tmp, "EXAMPLE");
        let (code, _, err) = invoke(
            &repo_dir,
            &[
                "create",
                "界界界 Review the feature",
                "--body",
                "requirements",
            ],
            Opts::piped(tmp.path()),
        );
        assert_eq!(code, 0, "{err}");

        let wt = tmp.path().join("wt-1");
        run_git(&repo_dir, &["branch", "task/example-1", "main"]);
        run_git(
            &repo_dir,
            &["worktree", "add", wt.to_str().unwrap(), "task/example-1"],
        );
        fs::write(wt.join("feature.txt"), "done\n").unwrap();
        run_git(&wt, &["add", "feature.txt"]);
        run_git(&wt, &["commit", "-m", "implement"]);

        let opts = Opts {
            stdout_columns: 50,
            stderr_columns: 47,
            ..Opts::styled(tmp.path())
        };
        let (code, out, err) = invoke(&repo_dir, &["merge", "1"], opts);
        assert_eq!(code, 0, "err={err}");
        assert_eq!(
            err,
            "🔄 \x1b[1;36mMerging\x1b[0m \x1b[4mEXAMPLE-1\x1b[0m (\x1b[3m界界…\x1b[0m) into local main...\n"
        );
        assert_eq!(
            out,
            "✅ \x1b[4mEXAMPLE-1\x1b[0m (\x1b[3m界界界 Rev…\x1b[0m) \x1b[1;32mmerged into local main.\x1b[0m\n"
        );
    }

    // 2. Merge conflict presentation across styled, NO_COLOR, dumb, and piped modes.
    for (name, styled) in [
        ("styled", true),
        ("no_color", false),
        ("dumb", false),
        ("piped", false),
    ] {
        let tmp = TempDir::new().unwrap();
        let repo_dir = init_repo_with_tasks(&tmp, "EXAMPLE");
        fs::write(repo_dir.join("conflict"), "base\n").unwrap();
        run_git(&repo_dir, &["add", "conflict"]);
        run_git(&repo_dir, &["commit", "-m", "base conflict file"]);

        let (code, _, err) = invoke(
            &repo_dir,
            &["create", "Conflict", "--body", "requirements"],
            Opts::piped(tmp.path()),
        );
        assert_eq!(code, 0, "{name}: {err}");

        let wt = fs::canonicalize(tmp.path()).unwrap().join("wt-conflict");
        run_git(&repo_dir, &["branch", "task/example-1", "main"]);
        run_git(
            &repo_dir,
            &["worktree", "add", wt.to_str().unwrap(), "task/example-1"],
        );
        fs::write(wt.join("conflict"), "task\n").unwrap();
        run_git(&wt, &["add", "conflict"]);
        run_git(&wt, &["commit", "-m", "task side"]);

        fs::write(repo_dir.join("conflict"), "main\n").unwrap();
        run_git(&repo_dir, &["add", "conflict"]);
        run_git(&repo_dir, &["commit", "-m", "main side"]);

        let mode_opts = match name {
            "styled" => Opts::styled(tmp.path()),
            "no_color" => Opts::no_color(tmp.path()),
            "dumb" => Opts::dumb(tmp.path()),
            "piped" => Opts::piped(tmp.path()),
            _ => unreachable!(),
        };
        let (code, out, err) = invoke(&repo_dir, &["merge", "1"], mode_opts);
        assert_eq!(code, 1, "{name}: expected conflict exit 1");
        assert!(out.is_empty(), "{name}: stdout must be empty, got {out:?}");
        let wt_disp = wt.display();
        let want_err = if styled {
            format!(
                "🔄 \x1b[1;36mMerging\x1b[0m \x1b[4mEXAMPLE-1\x1b[0m (\x1b[3mConflict\x1b[0m) into local main...\n🚫 EXAMPLE-1 needs attention: \x1b[4mmerge conflict; main is unchanged\x1b[0m. In {wt_disp}, merge main, resolve and commit, then retry with `tasks merge 1`.\n"
            )
        } else {
            format!(
                "Merging EXAMPLE-1 (Conflict) into local main...\nEXAMPLE-1 needs attention: merge conflict; main is unchanged. In {wt_disp}, merge main, resolve and commit, then retry with `tasks merge 1`.\n"
            )
        };
        assert_eq!(err, want_err, "{name}: stderr mismatch");

        // Task status should now be recorded as blocked.
        let (_, list_out, _) = invoke(&repo_dir, &["list", "blocked"], Opts::piped(tmp.path()));
        assert!(
            list_out.contains("EXAMPLE-1\tblocked\tConflict"),
            "{name}: expected blocked status, got {list_out:?}"
        );
    }
}

fn spawn_tasks_in_pty(
    tasks_bin: &Path,
    cwd: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    cols: u16,
) -> (i32, String) {
    use std::io::Read;
    use std::os::fd::FromRawFd;

    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let mut ws = libc::winsize {
        ws_row: 24,
        ws_col: cols,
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

    // Disable ONLCR so we compare raw `\n` instead of `\r\n`.
    unsafe {
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave, &mut tio) == 0 {
            tio.c_oflag &= !libc::ONLCR;
            let _ = libc::tcsetattr(slave, libc::TCSANOW, &tio);
        }
    }

    let slave_in = unsafe { std::process::Stdio::from_raw_fd(libc::dup(slave)) };
    let slave_out = unsafe { std::process::Stdio::from_raw_fd(libc::dup(slave)) };
    let slave_err = unsafe { std::process::Stdio::from_raw_fd(slave) };

    let mut cmd = Command::new(tasks_bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(slave_in)
        .stdout(slave_out)
        .stderr(slave_err)
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().expect("spawn tasks in pty");
    drop(cmd);
    unsafe {
        libc::close(slave);
    }

    let mut reader = unsafe { fs::File::from_raw_fd(master) };
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf);
    let status = child.wait().expect("wait tasks");
    (
        status.code().unwrap_or(1),
        String::from_utf8_lossy(&buf).into_owned(),
    )
}

#[test]
fn test_launch_pi_completion_headlines_in_real_pty() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_repo_with_tasks(&tmp, "EXAMPLE");

    for title in [
        "Ready for review task",
        "No changes task",
        "Done remains task",
    ] {
        let (code, _, err) = invoke(
            &repo_dir,
            &["create", title, "--body", "details"],
            Opts::piped(tmp.path()),
        );
        assert_eq!(code, 0, "{err}");
    }
    commit_status(&repo_dir, tmp.path(), 3, "done");

    // Fake `pi` executable that commits when FAKE_PI_COMMIT=1, otherwise exits cleanly.
    let fake_bin = tmp.path().join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let fake_pi = fake_bin.join("pi");
    fs::write(
        &fake_pi,
        r#"#!/bin/sh
set -e
session=""
while [ $# -gt 0 ]; do
    case "$1" in
        --session) session="$2"; shift 2 ;;
        --) shift; break ;;
        *) shift ;;
    esac
done
if [ "${FAKE_PI_COMMIT:-0}" = "1" ]; then
    wt=$(python3 -c 'import json,sys; print(json.loads(open(sys.argv[1]).readline())["cwd"])' "$session")
    printf 'impl\n' > "$wt/work.txt"
    git -C "$wt" add work.txt
    git -C "$wt" -c user.name=Tester -c user.email=tester@example.invalid -c commit.gpgsign=false commit -q -m "fake pi work"
fi
exit 0
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_pi).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_pi, perms).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{orig_path}", fake_bin.display());
    let home_str = tmp.path().to_str().unwrap();
    let tasks_bin = Path::new(env!("CARGO_BIN_EXE_tasks"));

    // 1. `tasks run 1 --no-merge` with commit -> `✅ ... ready for review.`
    let (code, out) = spawn_tasks_in_pty(
        tasks_bin,
        &repo_dir,
        &["run", "1", "--no-merge"],
        &[
            ("PATH", &path_env),
            ("HOME", home_str),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("FAKE_PI_COMMIT", "1"),
        ],
        120,
    );
    assert_eq!(code, 0, "run --no-merge failed:\n{out}");
    assert!(
        out.contains("\x1b[4mEXAMPLE-1\x1b[0m: \x1b[3mReady for review task\x1b[0m\n"),
        "missing styled launch diagnostic:\n{out:?}"
    );
    assert!(
        out.contains(
            "✅ \x1b[4mEXAMPLE-1\x1b[0m (\x1b[3mReady for review task\x1b[0m) \x1b[1;32mready for review\x1b[0m.\n"
        ),
        "missing ready for review headline:\n{out:?}"
    );

    // 2. `tasks run 2` with no changes -> `✅ ... closed without changes.`
    let (code, out) = spawn_tasks_in_pty(
        tasks_bin,
        &repo_dir,
        &["run", "2"],
        &[
            ("PATH", &path_env),
            ("HOME", home_str),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("FAKE_PI_COMMIT", "0"),
        ],
        120,
    );
    assert_eq!(code, 0, "run no-changes failed:\n{out}");
    assert!(
        out.contains(
            "✅ \x1b[4mEXAMPLE-2\x1b[0m (\x1b[3mNo changes task\x1b[0m) \x1b[1;32mclosed without changes\x1b[0m.\n"
        ),
        "missing closed without changes headline:\n{out:?}"
    );

    // 3. `tasks pi 3` on a `done` task with no changes -> `ℹ️ ... remains done without new changes.`
    let (code, out) = spawn_tasks_in_pty(
        tasks_bin,
        &repo_dir,
        &["pi", "3"],
        &[
            ("PATH", &path_env),
            ("HOME", home_str),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("FAKE_PI_COMMIT", "0"),
        ],
        120,
    );
    assert_eq!(code, 0, "pi remains done failed:\n{out}");
    assert!(
        out.contains(
            "ℹ️ \x1b[4mEXAMPLE-3\x1b[0m (\x1b[3mDone remains task\x1b[0m) \x1b[1;36mremains done without new changes\x1b[0m.\n"
        ),
        "missing remains done headline:\n{out:?}"
    );
}
