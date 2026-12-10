use std::fs;
use std::path::Path;
use std::time::Duration;

use crate::fixtures::{
    CliOpts, PtyRunConfig, SplitPtyMode, clean_env, init_tasks_repo, init_tasks_repo_with,
    invoke_cli, invoke_cli_with as invoke, run_git_with_home, run_tasks_piped,
    run_tasks_pty_combined, set_task_status, spawn_split_pty, tasks_cmd, write_executable,
};

use tasks::cli::workflow::{task_lock_path, watch_status_loop_with_status};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::state::{StateLock, repo_state_dir};
use tasks::terminal::ProgramStatus;
use tempfile::TempDir;

fn styled_opts(home: &Path) -> CliOpts<'_> {
    CliOpts::styled_tty(home, 120)
}

fn no_color_opts(home: &Path) -> CliOpts<'_> {
    CliOpts {
        no_color: Some("1"),
        ..styled_opts(home)
    }
}

fn dumb_opts(home: &Path) -> CliOpts<'_> {
    CliOpts {
        term: Some("dumb"),
        ..styled_opts(home)
    }
}

#[test]
fn listing_search_and_bare_recent_tty_and_piped_presentation() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "EXAMPLE");

    for (title, status) in [
        ("Open task", "open"),
        ("Active task", "active"),
        ("Blocked task", "blocked"),
        ("Done task", "done"),
        ("Merged task", "merged"),
        ("Closed task", "closed"),
    ] {
        let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", title, "--body", "details"]);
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
            set_task_status(&repo_dir, &home, n, status);
        }
    }

    // Archive task 6 (closed).
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["archive", "6"]);
    assert_eq!(code, 0, "{err}");

    // Hold example-2.lock so task 2's effective status is genuinely `active`.
    let opened = open_fail_closed(&repo_dir, &clean_env(&home), &OpenHooks::default()).unwrap();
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
        styled_opts(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert!(err.is_empty(), "{err}");
    let want_styled = concat!(
        "\x1b[4mEXAMPLE-1\x1b[0m  \x1b[32mopen\x1b[0m     \x1b[3mOpen task\x1b[0m (\x1b[31mM\x1b[0m)\n",
        "\x1b[4mEXAMPLE-2\x1b[0m  \x1b[36mactive\x1b[0m   \x1b[3mActive task\x1b[0m\n",
        "\x1b[4mEXAMPLE-3\x1b[0m  \x1b[33mblocked\x1b[0m  \x1b[3mBlocked task\x1b[0m\n",
        "\x1b[4mEXAMPLE-4\x1b[0m  \x1b[32mdone\x1b[0m     \x1b[3mDone task\x1b[0m\n",
        "\x1b[4mEXAMPLE-5\x1b[0m  \x1b[32mmerged\x1b[0m   \x1b[3mMerged task\x1b[0m\n",
        "\x1b[4mEXAMPLE-6\x1b[0m  \x1b[2mclosed\x1b[0m   \x1b[3mClosed task\x1b[0m (archived)\n",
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
    for opts in [no_color_opts(tmp.path()), dumb_opts(tmp.path())] {
        let (code, out, err) = invoke(&repo_dir, &["list", "all", "--include-archived"], opts);
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, want_unstyled_tty);
    }

    // 3. Piped stdout: exact tab-separated plain output.
    let (code, out, err) = invoke(
        &repo_dir,
        &["list", "all", "--include-archived"],
        CliOpts::piped(tmp.path()),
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
    let (code, out, err) = invoke(&repo_dir, &["search", "Open task"], styled_opts(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "\x1b[4mEXAMPLE-1\x1b[0m  \x1b[32mopen\x1b[0m  \x1b[3mOpen task\x1b[0m (\x1b[31mM\x1b[0m)\n"
    );

    // 5. Bare `tasks` recent: bold heading, non-archived descending order, aligned TTY columns + help.
    let (code, out, err) = invoke(&repo_dir, &[], styled_opts(tmp.path()));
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
    let (code, out, err) = invoke(&repo_dir, &[], CliOpts::piped(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert!(
        out.starts_with("Recent tasks:\nEXAMPLE-5\tmerged\tMerged task\n"),
        "bare tasks piped:\n{out:?}"
    );
}

#[test]
fn empty_state_hints_across_list_search_and_bare_recent() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "HINT");

    // 1. Empty store bare `tasks` prints creation hint on stdout.
    let (code, out, err) = invoke(&repo_dir, &[], styled_opts(&home));
    assert_eq!(code, 0, "{err}");
    assert!(err.is_empty(), "{err}");
    assert!(
        out.starts_with(
            "\x1b[1mRecent tasks:\x1b[0m\nNo tasks yet. Create one with: `tasks create \"Task title\"`\n\n"
        ),
        "got: {out:?}"
    );

    // 2. Empty store `tasks list` prints no uncompleted tasks hint on stderr.
    let (code, out, err) = invoke(&repo_dir, &["list"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 0);
    assert!(out.is_empty());
    assert_eq!(
        err,
        "There are no uncompleted tasks.\nRun `tasks list done` or `tasks list merged` to see completed tasks.\n"
    );

    // 3. `tasks list done` when empty prints no hint.
    let (code, out, err) = invoke(&repo_dir, &["list", "done"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 0);
    assert!(out.is_empty() && err.is_empty());

    // 4. `tasks search` / `tasks list --query` when empty prints filter hint on stderr.
    let (code, out, err) = invoke(
        &repo_dir,
        &["search", "missing"],
        CliOpts::piped(tmp.path()),
    );
    assert_eq!(code, 0);
    assert!(out.is_empty());
    assert_eq!(err, "No tasks match the specified filters.\n");

    // 5. With active and blocked tasks but no open tasks, `list open` advises both.
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Running task", "--body", "details"],
        CliOpts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Stopped task", "--body", "details"],
        CliOpts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    set_task_status(&repo_dir, &home, 1, "active");
    set_task_status(&repo_dir, &home, 2, "active"); // without lock -> effective blocked!

    let opened = open_fail_closed(&repo_dir, &clean_env(&home), &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let _live = StateLock::try_exclusive(&task_lock_path(&state_dir, "HINT", 1)).unwrap();

    let (code, out, err) = invoke(&repo_dir, &["list", "open"], CliOpts::piped(tmp.path()));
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
fn mutation_confirmations_tty_and_piped() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, _) = init_tasks_repo(&tmp, "EXAMPLE");

    // Create: styled, NO_COLOR, dumb, piped.
    let (code, out, err) = invoke(
        &repo_dir,
        &["create", "Task title", "--body", "details"],
        styled_opts(tmp.path()),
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
        no_color_opts(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "Created: EXAMPLE-2 Task title\n");

    let (code, out, err) = invoke(
        &repo_dir,
        &["create", "Task title", "--body", "details"],
        dumb_opts(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, "Created: EXAMPLE-3 Task title\n");

    let (code, out, err) = invoke(
        &repo_dir,
        &["create", "Scripted", "--body", "details"],
        CliOpts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    let p = Path::new(out.trim_end_matches('\n'));
    assert!(p.is_absolute() && p.exists(), "got: {out:?}");

    // Edit unchanged -> ℹ️ Unchanged.
    let (code, out, err) = invoke(
        &repo_dir,
        &["edit", "1", "--title", "Task title"],
        styled_opts(tmp.path()),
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
        styled_opts(tmp.path()),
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
        styled_opts(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "✅ \x1b[1;32mCommented on:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mRenamed title\x1b[0m\n"
    );

    let (code, out, err) = invoke(
        &repo_dir,
        &["close", "1", "--body", "done"],
        styled_opts(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "✅ \x1b[1;32mClosed:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mRenamed title\x1b[0m\n"
    );

    let (code, out, err) = invoke(&repo_dir, &["archive", "1"], styled_opts(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "✅ \x1b[1;32mArchived:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mRenamed title\x1b[0m\n"
    );

    let (code, out, err) = invoke(&repo_dir, &["unarchive", "1"], styled_opts(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out,
        "✅ \x1b[1;32mUnarchived:\x1b[0m \x1b[4;32mEXAMPLE-1\x1b[0m \x1b[3;32mRenamed title\x1b[0m\n"
    );
}

#[test]
fn merge_headlines_destination_width_and_conflict_presentation() {
    // 1. Destination width ellipsizing matching Go TestMergeHeadlinesUseDestinationWidth.
    {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, home) = init_tasks_repo(&tmp, "EXAMPLE");
        let (code, _, err) = invoke(
            &repo_dir,
            &[
                "create",
                "界界界 Review the feature",
                "--body",
                "requirements",
            ],
            CliOpts::piped(&home),
        );
        assert_eq!(code, 0, "{err}");

        let wt = tmp.path().join("wt-1");
        run_git_with_home(&repo_dir, &home, &["branch", "task/example-1", "main"]);
        run_git_with_home(
            &repo_dir,
            &home,
            &["worktree", "add", wt.to_str().unwrap(), "task/example-1"],
        );
        fs::write(wt.join("feature.txt"), "done\n").unwrap();
        run_git_with_home(&wt, &home, &["add", "feature.txt"]);
        run_git_with_home(&wt, &home, &["commit", "-m", "implement"]);

        let opts = CliOpts {
            stdout_columns: 50,
            stderr_columns: 47,
            ..styled_opts(&home)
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
    // A merge conflict leaves `main` unchanged, so build the conflicted repository
    // once and exercise all four presentation modes against it.
    {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, home) = init_tasks_repo(&tmp, "EXAMPLE");
        fs::write(repo_dir.join("conflict"), "base\n").unwrap();
        run_git_with_home(&repo_dir, &home, &["add", "conflict"]);
        run_git_with_home(&repo_dir, &home, &["commit", "-m", "base conflict file"]);

        let (code, _, err) = invoke(
            &repo_dir,
            &["create", "Conflict", "--body", "requirements"],
            CliOpts::piped(&home),
        );
        assert_eq!(code, 0, "{err}");

        let wt = fs::canonicalize(tmp.path()).unwrap().join("wt-conflict");
        run_git_with_home(&repo_dir, &home, &["branch", "task/example-1", "main"]);
        run_git_with_home(
            &repo_dir,
            &home,
            &["worktree", "add", wt.to_str().unwrap(), "task/example-1"],
        );
        fs::write(wt.join("conflict"), "task\n").unwrap();
        run_git_with_home(&wt, &home, &["add", "conflict"]);
        run_git_with_home(&wt, &home, &["commit", "-m", "task side"]);

        fs::write(repo_dir.join("conflict"), "main\n").unwrap();
        run_git_with_home(&repo_dir, &home, &["add", "conflict"]);
        run_git_with_home(&repo_dir, &home, &["commit", "-m", "main side"]);

        let wt_disp = wt.display();
        for (name, styled, mode_opts) in [
            ("styled", true, styled_opts(&home)),
            ("no_color", false, no_color_opts(&home)),
            ("dumb", false, dumb_opts(&home)),
            ("piped", false, CliOpts::piped(&home)),
        ] {
            let (code, out, err) = invoke(&repo_dir, &["merge", "1"], mode_opts);
            assert_eq!(code, 1, "{name}: expected conflict exit 1");
            assert!(out.is_empty(), "{name}: stdout must be empty, got {out:?}");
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
            let (_, list_out, _) = invoke(&repo_dir, &["list", "blocked"], CliOpts::piped(&home));
            assert!(
                list_out.contains("EXAMPLE-1\tblocked\tConflict"),
                "{name}: expected blocked status, got {list_out:?}"
            );
        }
    }
}

#[test]
fn launch_pi_completion_headlines_in_real_pty() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "EXAMPLE");

    for title in [
        "Ready for review task",
        "No changes task",
        "Done remains task",
    ] {
        let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", title, "--body", "details"]);
        assert_eq!(code, 0, "{err}");
    }
    set_task_status(&repo_dir, &home, 3, "done");

    // Fake `pi` executable that commits when FAKE_PI_COMMIT=1, otherwise exits cleanly.
    let fake_bin = tmp.path().join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let fake_pi = fake_bin.join("pi");
    write_executable(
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
    wt=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$session")
    printf 'impl\n' > "$wt/work.txt"
    git -C "$wt" add work.txt
    git -C "$wt" -c user.name=Tester -c user.email=tester@example.invalid -c commit.gpgsign=false commit -q -m "fake pi work"
fi
exit 0
"#,
    );

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let path_env = format!("{}:{orig_path}", fake_bin.display());

    // 1. `tasks run 1 --no-merge` with commit -> `✅ ... ready for review.`
    let (code, out) = run_tasks_pty_combined(
        &repo_dir,
        &home,
        &["run", "1", "--no-merge"],
        PtyRunConfig {
            extra_env: &[("PATH", &path_env), ("FAKE_PI_COMMIT", "1")],
            ..PtyRunConfig::default()
        },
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
    let (code, out) = run_tasks_pty_combined(
        &repo_dir,
        &home,
        &["run", "2"],
        PtyRunConfig {
            extra_env: &[("PATH", &path_env), ("FAKE_PI_COMMIT", "0")],
            ..PtyRunConfig::default()
        },
    );
    assert_eq!(code, 0, "run no-changes failed:\n{out}");
    assert!(
        out.contains(
            "✅ \x1b[4mEXAMPLE-2\x1b[0m (\x1b[3mNo changes task\x1b[0m) \x1b[1;32mclosed without changes\x1b[0m.\n"
        ),
        "missing closed without changes headline:\n{out:?}"
    );

    // 3. `tasks pi 3` on a `done` task with no changes -> `ℹ️ ... remains done without new changes.`
    let (code, out) = run_tasks_pty_combined(
        &repo_dir,
        &home,
        &["pi", "3"],
        PtyRunConfig {
            extra_env: &[("PATH", &path_env), ("FAKE_PI_COMMIT", "0")],
            ..PtyRunConfig::default()
        },
    );
    assert_eq!(code, 0, "pi remains done failed:\n{out}");
    assert!(
        out.contains(
            "ℹ️ \x1b[4mEXAMPLE-3\x1b[0m (\x1b[3mDone remains task\x1b[0m) \x1b[1;36mremains done without new changes\x1b[0m.\n"
        ),
        "missing remains done headline:\n{out:?}"
    );
}

#[test]
fn program_status_crud_preflight_and_watch_gating() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "PS");
    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(xdg.join("tasks")).unwrap();

    let tty_tmux = || CliOpts {
        xdg: Some(&xdg),
        stdin_is_tty: true,
        stdout_is_tty: true,
        stderr_is_tty: true,
        tmux: Some("/tmp/tmux-502/default,1,0"),
        ..CliOpts::piped(&home)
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

    // 2. Invalid `TASKS_TERMINAL_STATUS` fails BEFORE creating a task in `go` and emits no OSC 7501.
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
    let (_, list_out, _) = invoke_cli(&repo_dir, &home, &["list", "all"]);
    assert!(
        !list_out.contains("Should not commit"),
        "go must not commit when TASKS_TERMINAL_STATUS is invalid"
    );

    // 3. Preflight failure (task lock busy) must NOT emit OSC 7501 on stdout or stderr.
    let opened = open_fail_closed(&repo_dir, &clean_env(&home), &OpenHooks::default()).unwrap();
    let lock_path = task_lock_path(&repo_state_dir(&opened.common_dir), "PS", 1);
    let busy = StateLock::try_exclusive(&lock_path).unwrap();
    let (code, out, err) = invoke(&repo_dir, &["run", "1"], tty_tmux());
    assert_eq!(code, 1);
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "preflight failure must not emit OSC 7501; out={out:?} err={err:?}"
    );
    drop(busy);

    // 4. `status --watch`: rejects invalid TASKS_TERMINAL_STATUS and emits OSC 7501 when active.
    let mut watch_bad = tty_tmux();
    watch_bad.terminal_status_env = Some("nope");
    let (code, _, err) = invoke(&repo_dir, &["status", "--watch"], watch_bad);
    assert_eq!(code, 1);
    assert!(err.contains("TASKS_TERMINAL_STATUS"), "got: {err}");

    let run_lock_path = repo_state_dir(&opened.common_dir).join("run-1.lock");
    let _live_run = StateLock::try_exclusive(&run_lock_path).unwrap();

    let mut watch_out = Vec::new();
    let mut status_err = Vec::new();
    let mut ps = ProgramStatus::new(true, "/tmp/tmux-1", "xterm-256color");
    watch_status_loop_with_status(
        &repo_dir,
        &clean_env(&home),
        &mut watch_out,
        Duration::from_millis(1),
        Some(1),
        Some((&mut ps, &mut status_err)),
    )
    .unwrap();
    let status_text = String::from_utf8_lossy(&status_err);
    assert!(
        status_text.contains("7501;state=working:") && status_text.contains("7501;state=clear:"),
        "watch_status_loop_with_status should emit working+clear; got: {status_text:?}"
    );
}

#[test]
fn program_status_run_and_pi_tty_config_and_env_overrides() {
    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "PS");
    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(xdg.join("tasks")).unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &home, &["create", "Task 1", "--body", "Details"]);
    assert_eq!(code, 0, "{err}");

    // Install a mock `pi` that exits 17 so real binary runs past preflight and transitions
    // OSC 7501 `working` -> `error` strictly on stdout (never stderr).
    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    write_executable(&bin_dir.join("pi"), "#!/bin/sh\nexit 17\n");
    let test_path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let no_gitconfig = tmp.path().join(".nonexistent-gitconfig");

    let run_split_tty =
        |argv: &[&str], mode: SplitPtyMode, extra_env: &[(&str, &str)]| -> (i32, String, String) {
            let mut cmd = tasks_cmd(&repo_dir, &home);
            cmd.args(argv)
                .env("XDG_CONFIG_HOME", &xdg)
                .env("PATH", &test_path)
                .env("GIT_CONFIG_GLOBAL", &no_gitconfig)
                .env("TMUX", "/tmp/tmux-1000/default,1,0")
                .env("TERM", "xterm-256color");
            for &(k, v) in extra_env {
                cmd.env(k, v);
            }
            spawn_split_pty(cmd, mode, 24, 120, false).wait_code()
        };

    // 1. stdout_is_tty=true, stderr_is_tty=false -> emits OSC 7501 on stdout ONLY!
    let (code, out, err) = run_split_tty(&["run", "1"], SplitPtyMode::StdinStdout, &[]);
    assert_eq!(code, 17, "err={err:?}");
    assert!(
        !err.contains("7501"),
        "OSC 7501 must never be written to stderr; err={err:?}"
    );
    assert!(
        out.contains("\x1bPtmux;\x1b\x1b]7501;state=working:") && out.contains("7501;state=error:"),
        "expected working+error OSC 7501 on stdout, got: {out:?}"
    );

    // 2. stderr_is_tty=true, stdout_is_tty=false -> MUST NOT emit OSC 7501!
    let (code, out, err) = run_split_tty(&["run", "1"], SplitPtyMode::Stderr, &[]);
    assert_eq!(code, 17, "err={err:?}");
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "must not emit OSC 7501 when stdout is not a TTY; out={out:?} err={err:?}"
    );

    // 3. `terminal.status: false` in config.yml suppresses OSC 7501.
    fs::write(xdg.join("tasks/config.yml"), "terminal:\n  status: false\n").unwrap();
    let (code, out, err) = run_split_tty(&["run", "1"], SplitPtyMode::StdinStdout, &[]);
    assert_eq!(code, 17);
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "terminal.status=false must disable OSC 7501; out={out:?} err={err:?}"
    );

    // 4. `TASKS_TERMINAL_STATUS=on` overrides `terminal.status: false`!
    let (code, out, err) = run_split_tty(
        &["run", "1"],
        SplitPtyMode::StdinStdout,
        &[("TASKS_TERMINAL_STATUS", "on")],
    );
    assert_eq!(code, 17);
    assert!(!err.contains("7501"));
    assert!(
        out.contains("7501;state=working:") && out.contains("7501;state=error:"),
        "TASKS_TERMINAL_STATUS=on should override config on stdout; out={out:?}"
    );

    // 5. `TASKS_TERMINAL_STATUS=off` overrides `terminal.status: true`!
    fs::write(xdg.join("tasks/config.yml"), "terminal:\n  status: true\n").unwrap();
    let (code, out, err) = run_split_tty(
        &["run", "1"],
        SplitPtyMode::StdinStdout,
        &[("TASKS_TERMINAL_STATUS", "off")],
    );
    assert_eq!(code, 17);
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "TASKS_TERMINAL_STATUS=off should override config; out={out:?} err={err:?}"
    );

    // 6. `pi` does NOT emit OSC 7501 even when enabled.
    let (code, out, err) = run_split_tty(&["pi", "1"], SplitPtyMode::StdinStdout, &[]);
    assert_eq!(code, 17);
    assert!(
        !out.contains("7501") && !err.contains("7501"),
        "interactive pi must not emit OSC 7501; out={out:?} err={err:?}"
    );
}

#[test]
fn run_missing_pi_preflight_and_needs_attention_styling() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo_with(&tmp, "RUN", None, false);
    fs::write(repo.join(".gitignore"), ".agent-worktrees/\n").unwrap();
    run_git_with_home(&repo, &home, &["add", ".gitignore"]);
    run_git_with_home(&repo, &home, &["commit", "-m", "ignore worktrees"]);
    let (code, _, err) = invoke_cli(&repo, &home, &["init"]);
    assert_eq!(code, 0, "{err}");
    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Task one", "--body", "Do it"]);
    assert_eq!(code, 0, "{err}");

    // Missing `pi` on PATH fails cleanly BEFORE creating a worktree or printing launch header.
    let (code, out, err) =
        run_tasks_piped(&repo, &home, &["run", "1"], &[("PATH", "/usr/bin:/bin")]);
    assert_eq!(code, 1);
    assert!(out.is_empty(), "{out:?}");
    assert_eq!(err.trim(), "tasks: pi executable not found on PATH");
    assert!(!repo.join(".agent-worktrees").exists());

    // Mock `pi` returning `Needs attention:` on TTY highlights the label bold+underline.
    let bin_dir = tmp.path().join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let mock_pi = bin_dir.join("pi");
    write_executable(
        &mock_pi,
        r#"#!/bin/sh
printf '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"Needs attention: API key required."}]}}\n'
"#,
    );
    let path_env = format!(
        "{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
        bin_dir.display()
    );

    let (code, pty_out) = run_tasks_pty_combined(
        &repo,
        &home,
        &["run", "1"],
        PtyRunConfig::with_env(&[("PATH", &path_env)])
            .with_cols(100)
            .with_disable_onlcr(false),
    );
    assert_eq!(code, 1);
    assert!(
        pty_out.contains("\x1b[1;4mNeeds attention:\x1b[0m API key required."),
        "expected bold+underline Needs attention: label, got: {pty_out:?}"
    );
}
