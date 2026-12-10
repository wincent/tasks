use std::cell::Cell;
use std::fs;
use std::io::Read;
use std::os::unix::fs::symlink;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::common::{make_fifo, send_signal};
use crate::fixtures::{
    CliOpts, clean_env, create_task_record, init_tasks_repo, init_tasks_repo_with, invoke_cli,
    invoke_cli_with as invoke, open_pty_pair, run_git, set_task_status, tasks_cmd, test_sig_env,
};

use tasks::cli::workflow::{
    HomeAbbreviator, StatusTaskEntry, TaskSessionRecord, WATCH_ENTER, WATCH_IDLE_POLL_INTERVAL,
    WATCH_LEAVE, WATCH_POLL_INTERVAL, WatchError, WatchProgramStatus, WatchSnapshot,
    WatchStateCollector, WatchWaitEvent, WatchedTask, build_status_report, describe_task_activity,
    ensure_task_worktree, format_activity_duration, format_elapsed_duration, format_watch_frame,
    next_activity_step, next_elapsed_step, next_watch_wait, prepare_pi_session, read_task_session,
    render_watch_lines, run_lock_path, task_lock_path, watch_status_loop, watch_status_with_clock,
    write_task_session,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::query::format_utc_rfc3339_nano;
use tasks::state::{StateLock, repo_state_dir};
use tasks::store::TaskStore;
use tasks::tail::SessionActivity;
use tasks::terminal::{Presentation, ProgramStatus, display_width, plain};
use tempfile::TempDir;

fn write_session_fixture(
    state_dir: &Path,
    number: usize,
    worktree: &Path,
    branch: &str,
    started: SystemTime,
    entries: &[String],
) -> PathBuf {
    let sessions_dir = state_dir.join("sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    let id = format!("00000000-0000-4000-a000-{number:012}");
    let session_file = sessions_dir.join(format!("{id}.jsonl"));
    let header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": id,
        "cwd": worktree.to_string_lossy(),
        "timestamp": format_utc_rfc3339_nano(started),
    });
    let mut content = format!("{}\n", serde_json::to_string(&header).unwrap());
    for entry in entries {
        content.push_str(entry);
        content.push('\n');
    }
    fs::write(&session_file, content).unwrap();
    let record = TaskSessionRecord {
        worktree: worktree.to_string_lossy().into_owned(),
        branch: branch.to_owned(),
        session_id: Some(id),
        session_file: session_file.to_string_lossy().into_owned(),
        ..Default::default()
    };
    write_task_session(state_dir, number, &record).unwrap();
    session_file
}

#[test]
fn home_abbreviator_matches_go_cases() {
    for (home, path, want) in [
        (
            "/Users/alice",
            "/Users/alice/code/tasks/.agent-worktrees/tasks-306",
            "~/code/tasks/.agent-worktrees/tasks-306",
        ),
        (
            "/Users/alice",
            "/Users/alice/.pi/agent/sessions/dev.wincent.tasks/session.jsonl",
            "~/.pi/agent/sessions/dev.wincent.tasks/session.jsonl",
        ),
        ("/Users/alice", "/Users/alice", "~"),
        ("/Users/alice", "/Users/alice/", "~"),
        ("/Users/alice/", "/Users/alice/checkout", "~/checkout"),
        ("/Users/alice", "/Users/alice//checkout", "~/checkout"),
        (
            "/Users/alice",
            "/Users/alice2/checkout",
            "/Users/alice2/checkout",
        ),
        ("/Users/alice", "/tmp/checkout", "/tmp/checkout"),
        ("", "/Users/alice/checkout", "/Users/alice/checkout"),
        ("/", "/tmp/checkout", "/tmp/checkout"),
        ("///", "/", "/"),
        (
            "relative/home",
            "relative/home/checkout",
            "relative/home/checkout",
        ),
    ] {
        let abbr = HomeAbbreviator::new(Some(Path::new(home)));
        assert_eq!(
            abbr.abbreviate(path),
            want,
            "abbreviate({path:?}) with home {home:?}"
        );
    }

    // Unset HOME leaves paths untouched.
    assert_eq!(
        HomeAbbreviator::new(None).abbreviate("/Users/alice/checkout"),
        "/Users/alice/checkout"
    );

    // Symlinked home abbreviates both literal and resolved prefixes.
    let tmp = TempDir::new().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    let real_home = base.join("real-home");
    fs::create_dir(&real_home).unwrap();
    let link_home = base.join("link-home");
    symlink(&real_home, &link_home).unwrap();

    let abbr = HomeAbbreviator::new(Some(&link_home));
    assert_eq!(
        abbr.abbreviate(&link_home.join(".pi/session.jsonl").to_string_lossy()),
        "~/.pi/session.jsonl"
    );
    assert_eq!(
        abbr.abbreviate(&real_home.join("code/wt").to_string_lossy()),
        "~/code/wt"
    );
    assert_eq!(abbr.abbreviate(&link_home.to_string_lossy()), "~");
    assert_eq!(abbr.abbreviate(&real_home.to_string_lossy()), "~");
    let sibling = base.join("real-home-other/wt");
    assert_eq!(
        abbr.abbreviate(&sibling.to_string_lossy()),
        sibling.to_string_lossy()
    );

    // Symlinked home pointing to "/" is ignored.
    let root_link = tmp.path().join("root-link");
    symlink(Path::new("/"), &root_link).unwrap();
    assert_eq!(
        HomeAbbreviator::new(Some(&root_link)).abbreviate("/tmp/checkout"),
        "/tmp/checkout"
    );
}

#[test]
fn task_session_record_start_finish_and_crashed_recovery() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let scope = tmp.path().join("repo");
    let wt = tmp.path().join("wt-1");
    let home = tmp.path().join("home");
    fs::create_dir_all(&scope).unwrap();
    fs::create_dir_all(&wt).unwrap();
    fs::create_dir_all(&home).unwrap();

    let t0 = UNIX_EPOCH + Duration::from_secs(1_775_037_600);
    let mut rec = prepare_pi_session(
        &state_dir,
        &scope,
        &wt,
        "refs/heads/task/demo-1-a",
        1,
        Some(&home),
        None,
    )
    .unwrap();
    assert!(rec.started_at.is_empty());
    assert_eq!(rec.pid, None);
    assert_eq!(rec.elapsed_ms, None);

    // Run 1: 12.5 seconds.
    rec.start_run(t0);
    assert_eq!(rec.pid, Some(std::process::id()));
    assert_eq!(rec.started_at, format_utc_rfc3339_nano(t0));
    write_task_session(&state_dir, 1, &rec).unwrap();

    let loaded = read_task_session(&state_dir, 1).unwrap().unwrap();
    assert_eq!(loaded.pid, Some(std::process::id()));
    assert_eq!(loaded.started_at, rec.started_at);

    rec.finish_run(t0 + Duration::from_millis(12_500));
    assert!(rec.started_at.is_empty());
    assert_eq!(rec.pid, None);
    assert_eq!(rec.elapsed_ms, Some(12_500));

    // Run 2: 7.25 seconds -> accumulates to 19.75s.
    rec.start_run(t0 + Duration::from_secs(20));
    rec.finish_run(t0 + Duration::from_millis(27_250));
    assert_eq!(rec.elapsed_ms, Some(19_750));
    write_task_session(&state_dir, 1, &rec).unwrap();

    // Run 3 crashes: started_at remains set, session has last activity 4.5s after start.
    let crash_start = t0 + Duration::from_secs(30);
    rec.start_run(crash_start);
    write_task_session(&state_dir, 1, &rec).unwrap();
    let act_ts = format_utc_rfc3339_nano(crash_start + Duration::from_millis(4_500));
    let mut sess = fs::read_to_string(&rec.session_file).unwrap();
    sess.push_str(&format!(
        "{{\"type\":\"message\",\"timestamp\":\"{act_ts}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Working\"}}]}}}}\n"
    ));
    fs::write(&rec.session_file, sess).unwrap();

    // Preparing session for rerun recovers crashed segment: 19_750 + 4_500 = 24_250ms.
    let resumed = prepare_pi_session(
        &state_dir,
        &scope,
        &wt,
        "refs/heads/task/demo-1-a",
        1,
        Some(&home),
        None,
    )
    .unwrap();
    assert_eq!(resumed.elapsed_ms, Some(24_250));
    assert_eq!(resumed.session_file, rec.session_file);
    assert_eq!(resumed.session_id, rec.session_id);
}

#[test]
fn describe_activity_semantics_and_json_schema() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE").0;

    for title in [
        "Live running task",
        "Merging active task",
        "Crashed active task",
        "Done task merging",
        "Legacy lock task",
    ] {
        let (code, _, err) = invoke(
            &repo_dir,
            &["create", title, "--body", "details"],
            CliOpts::piped(tmp.path()),
        );
        assert_eq!(code, 0, "{err}");
    }

    set_task_status(&repo_dir, tmp.path(), 1, "active");
    set_task_status(&repo_dir, tmp.path(), 2, "active");
    set_task_status(&repo_dir, tmp.path(), 3, "active");
    set_task_status(&repo_dir, tmp.path(), 4, "done");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let _ = fs::remove_dir_all(&state_dir);

    // Read-only probe when state_dir doesn't exist must not create it.
    let store = TaskStore::open(&opened, &env).unwrap();
    let initial = build_status_report(&opened, &env, &store).unwrap();
    assert!(!state_dir.exists(), "status must not create state dir");
    // Tasks 1, 2, 3 are `active` in git without locks -> reported as blocked!
    assert_eq!(initial.tasks.len(), 3);
    assert!(initial.tasks.iter().all(|t| t.status == "blocked"));

    let t0 = UNIX_EPOCH + Duration::from_secs(1_775_037_600);
    // Task 1: live run with run-1.lock held, PID & started_at set.
    let sess1 = write_session_fixture(
        &state_dir,
        1,
        &repo_dir,
        "refs/heads/task/example-1-a",
        t0,
        &[],
    );
    let mut rec1 = read_task_session(&state_dir, 1).unwrap().unwrap();
    rec1.started_at = format_utc_rfc3339_nano(t0);
    rec1.pid = Some(98765);
    write_task_session(&state_dir, 1, &rec1).unwrap();
    let _run_lock1 = StateLock::try_exclusive(&run_lock_path(&state_dir, 1)).unwrap();

    // Task 2: active in git, run-2.lock released, example-2.lock held (post-Pi merge), elapsed_ms=90s.
    write_session_fixture(
        &state_dir,
        2,
        &repo_dir,
        "refs/heads/task/example-2-b",
        t0,
        &[],
    );
    let mut rec2 = read_task_session(&state_dir, 2).unwrap().unwrap();
    rec2.set_elapsed_duration(Duration::from_secs(90));
    write_task_session(&state_dir, 2, &rec2).unwrap();
    let run_lock2 = StateLock::try_exclusive(&run_lock_path(&state_dir, 2)).unwrap();
    drop(run_lock2);
    let _task_lock2 = StateLock::try_exclusive(&task_lock_path(&state_dir, "EXAMPLE", 2)).unwrap();

    // Task 3: active in git, both locks released -> crashed -> blocked with stopped reason.
    write_session_fixture(
        &state_dir,
        3,
        &repo_dir,
        "refs/heads/task/example-3-c",
        t0,
        &[],
    );
    let mut rec3 = read_task_session(&state_dir, 3).unwrap().unwrap();
    rec3.set_elapsed_duration(Duration::from_secs(45));
    write_task_session(&state_dir, 3, &rec3).unwrap();

    // Task 4: done in git with example-4.lock held (e.g. `tasks merge 4`) -> stays done, excluded!
    write_session_fixture(
        &state_dir,
        4,
        &repo_dir,
        "refs/heads/task/example-4-d",
        t0,
        &[],
    );
    let _task_lock4 = StateLock::try_exclusive(&task_lock_path(&state_dir, "EXAMPLE", 4)).unwrap();

    // Task 5: legacy claim with empty branch + example-5.lock held -> active without PID.
    write_task_session(
        &state_dir,
        5,
        &TaskSessionRecord {
            worktree: repo_dir.to_string_lossy().into_owned(),
            branch: String::new(),
            pid: Some(55555),
            ..Default::default()
        },
    )
    .unwrap();
    let _task_lock5 = StateLock::try_exclusive(&task_lock_path(&state_dir, "EXAMPLE", 5)).unwrap();

    // Direct describe_task_activity checks.
    let d1 = describe_task_activity(&state_dir, &store.read(1).unwrap(), false).unwrap();
    assert!(d1.live && d1.status == "active" && d1.pid == Some(98765));

    let d2 = describe_task_activity(&state_dir, &store.read(2).unwrap(), false).unwrap();
    assert!(!d2.live && d2.status == "active" && d2.pid.is_none() && d2.reason.is_none());

    let d3 = describe_task_activity(&state_dir, &store.read(3).unwrap(), false).unwrap();
    assert!(
        !d3.live
            && d3.status == "blocked"
            && d3.reason.as_deref()
                == Some("previous run stopped; run this task again to continue")
    );

    let d4 = describe_task_activity(&state_dir, &store.read(4).unwrap(), false).unwrap();
    assert!(!d4.live && d4.status == "done");

    let d5 = describe_task_activity(&state_dir, &store.read(5).unwrap(), false).unwrap();
    assert!(d5.live && d5.status == "active" && d5.pid.is_none());

    // `status --json` output matches Go taskActivity schema exactly.
    let (code, json_out, err) =
        invoke(&repo_dir, &["status", "--json"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 0, "{err}");
    let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed["merging"], false);
    let tasks = parsed["tasks"].as_array().unwrap();
    let numbers: Vec<u64> = tasks
        .iter()
        .map(|t| t["number"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers, vec![1, 2, 3, 5]);

    // Verify exact field set for task 1 (no extra `id` or `activity` fields, unabbreviated paths).
    let obj1 = tasks[0].as_object().unwrap();
    assert_eq!(obj1.get("number").unwrap(), 1);
    assert_eq!(obj1.get("title").unwrap(), "Live running task");
    assert_eq!(obj1.get("status").unwrap(), "active");
    assert_eq!(obj1.get("pid").unwrap(), 98765);
    assert_eq!(
        obj1.get("worktree").unwrap(),
        repo_dir.to_string_lossy().as_ref()
    );
    assert_eq!(
        obj1.get("session").unwrap(),
        sess1.to_string_lossy().as_ref()
    );
    assert!(!obj1.contains_key("reason"));
    assert!(!obj1.contains_key("id"));
    assert!(!obj1.contains_key("activity"));

    // Watch collector tracks ticking vs frozen elapsed properly.
    let mut collector = WatchStateCollector::new(state_dir.clone());
    let snap = collector.collect(Some(&store), None, t0 + Duration::from_secs(10));
    assert_eq!(snap.tasks.len(), 4);
    assert!(
        snap.tasks[0].ticking
            && snap.tasks[0].elapsed_at(t0 + Duration::from_secs(10)) == Duration::from_secs(10)
    );
    assert!(
        !snap.tasks[1].ticking
            && snap.tasks[1].has_elapsed
            && snap.tasks[1].elapsed == Duration::from_secs(90)
    );
    assert!(
        !snap.tasks[2].ticking
            && snap.tasks[2].has_elapsed
            && snap.tasks[2].elapsed == Duration::from_secs(45)
    );
    collector.close();
}

#[test]
fn status_human_formatting_styled_piped_and_home_abbreviation() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE").0;

    // Idle state.
    for cmd in ["status", "st"] {
        let (code, out, err) = invoke(&repo_dir, &[cmd], CliOpts::piped(tmp.path()));
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, "No active runs, merges or blocked tasks.\n");
    }

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    // Merging-only state: piped vs styled TTY.
    let merge_lock = StateLock::try_exclusive(&state_dir.join("merge.lock")).unwrap();
    let (code, piped_merge, err) = invoke(&repo_dir, &["status"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 0, "{err}");
    assert_eq!(piped_merge, "A local merge operation is in progress.\n");

    let (code, styled_merge, err) =
        invoke(&repo_dir, &["status"], CliOpts::styled_tty(tmp.path(), 80));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        styled_merge,
        "🔄 \x1b[1;36mA local merge operation is in progress.\x1b[0m\n"
    );
    drop(merge_lock);

    // Symlinked HOME + dirty control characters + sibling prefix.
    let home_base = TempDir::new().unwrap();
    let base = fs::canonicalize(home_base.path()).unwrap();
    let real_home = base.join("home/alice");
    fs::create_dir_all(&real_home).unwrap();
    let link_home = base.join("home-link");
    symlink(&real_home, &link_home).unwrap();

    for title in ["Home paths", "Outside home"] {
        let (code, _, err) = invoke(
            &repo_dir,
            &["create", title, "--body", "details"],
            CliOpts::piped(tmp.path()),
        );
        assert_eq!(code, 0, "{err}");
    }
    set_task_status(&repo_dir, tmp.path(), 1, "blocked");
    set_task_status(&repo_dir, tmp.path(), 2, "blocked");

    let wt1 = real_home.join("code/tasks/.agent-worktrees/wt-1");
    let sess1 = link_home.join(".pi/agent/sessions/s1.jsonl");
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: wt1.to_string_lossy().into_owned(),
            branch: "refs/heads/task/example-1".to_string(),
            session_file: sess1.to_string_lossy().into_owned(),
            reason: format!("kept {}", wt1.display()),
            ..Default::default()
        },
    )
    .unwrap();

    let wt2 = base.join("home/alice2/wt-2");
    let sess2 = base.join("other/s2.jsonl");
    write_task_session(
        &state_dir,
        2,
        &TaskSessionRecord {
            worktree: wt2.to_string_lossy().into_owned(),
            branch: "refs/heads/task/example-2".to_string(),
            session_file: sess2.to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .unwrap();

    let want_plain = format!(
        "EXAMPLE-1  blocked  Home paths\n  Checkout: ~/code/tasks/.agent-worktrees/wt-1\n  Session: ~/.pi/agent/sessions/s1.jsonl\n  kept {}\nEXAMPLE-2  blocked  Outside home\n  Checkout: {}\n  Session: {}\n",
        wt1.display(),
        wt2.display(),
        sess2.display()
    );

    for cmd in ["status", "st"] {
        let (code, out, err) = invoke(&repo_dir, &[cmd], CliOpts::piped(&link_home));
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, want_plain);
    }

    // Styled TTY output has underline ID, yellow blocked, italic title.
    let (code, styled_out, err) =
        invoke(&repo_dir, &["status"], CliOpts::styled_tty(&link_home, 100));
    assert_eq!(code, 0, "{err}");
    assert!(
        styled_out.contains(
            "\x1b[4mEXAMPLE-1\x1b[0m  \x1b[33mblocked\x1b[0m  \x1b[3mHome paths\x1b[0m\n"
        ),
        "got: {styled_out:?}"
    );
    assert!(styled_out.contains("  Checkout: ~/code/tasks/.agent-worktrees/wt-1\n"));
    assert!(styled_out.contains("  Session: ~/.pi/agent/sessions/s1.jsonl\n"));

    // Unset HOME prints full paths.
    let mut no_home = CliOpts::piped(&link_home);
    no_home.home = None;
    let (code, full_out, err) = invoke(&repo_dir, &["status"], no_home);
    assert_eq!(code, 0, "{err}");
    assert!(full_out.contains(&format!("  Checkout: {}\n", wt1.display())));
    assert!(full_out.contains(&format!("  Session: {}\n", sess1.display())));

    // Interactive TTY sanitizes control characters after home abbreviation.
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: format!(
                "{}/wt-\x1b]52;c;ZGF0YQ==\x07\u{9b}31m1\x1b[0m",
                real_home.display()
            ),
            branch: "refs/heads/task/example-1".to_string(),
            session_file: format!("{}/sess-\x1b]0;title\x1b\x1b\\.jsonl", link_home.display()),
            ..Default::default()
        },
    )
    .unwrap();
    let mut dumb_tty = CliOpts::styled_tty(&link_home, 100);
    dumb_tty.term = Some("dumb");
    let (code, clean_tty, err) = invoke(&repo_dir, &["status"], dumb_tty);
    assert_eq!(code, 0, "{err}");
    assert!(
        clean_tty.contains("  Checkout: ~/wt-1\n  Session: ~/sess-.jsonl\n"),
        "got: {clean_tty:?}"
    );
}

#[test]
fn watch_duration_formatting_and_next_wait_alignment() {
    for (ms, want_act, want_act_step_ms, want_elapsed, want_elapsed_step_ms) in [
        (0u64, "0.0s", 100u64, "0s", 1000u64),
        (50, "0.0s", 50, "0s", 950),
        (99, "0.0s", 1, "0s", 901),
        (100, "0.1s", 100, "0s", 900),
        (1_400, "1.4s", 100, "1s", 600),
        (1_500, "1.5s", 100, "1s", 500),
        (1_540, "1.5s", 60, "1s", 460),
        (29_900, "29.9s", 100, "29s", 100),
        (29_999, "29.9s", 1, "29s", 1),
        (30_000, "30s", 1000, "30s", 1000),
        (30_250, "30s", 750, "30s", 750),
        (30_999, "30s", 1, "30s", 1),
        (31_000, "31s", 1000, "31s", 1000),
        (119_000, "119s", 1000, "119s", 1000),
        (119_999, "119s", 1, "119s", 1),
        (120_000, "2m0s", 1000, "2m0s", 1000),
        (125_400, "2m5s", 600, "2m5s", 600),
        (59 * 60 * 1000 + 30_000, "59m30s", 1000, "59m30s", 1000),
        (3600 * 1000, "1h0m0s", 1000, "1h0m0s", 1000),
        (
            3600 * 1000 + 5 * 60 * 1000 + 15_000,
            "1h5m15s",
            1000,
            "1h5m15s",
            1000,
        ),
    ] {
        let d = Duration::from_millis(ms);
        assert_eq!(format_activity_duration(d), want_act, "ms={ms}");
        assert_eq!(
            next_activity_step(d),
            Duration::from_millis(want_act_step_ms),
            "ms={ms}"
        );
        assert_eq!(format_elapsed_duration(d), want_elapsed, "ms={ms}");
        assert_eq!(
            next_elapsed_step(d),
            Duration::from_millis(want_elapsed_step_ms),
            "ms={ms}"
        );
    }

    let now = UNIX_EPOCH + Duration::from_secs(1_775_037_900);

    // Idle snapshot polls at 1s.
    assert_eq!(
        next_watch_wait(&WatchSnapshot::default(), now),
        (WATCH_IDLE_POLL_INTERVAL, true)
    );

    // Active ticking task 100ms before next 1s boundary aligns to 100ms without re-polling.
    let snap = WatchSnapshot {
        tasks: vec![WatchedTask {
            info: StatusTaskEntry {
                number: 1,
                title: "T".to_string(),
                status: "active".to_string(),
                pid: None,
                worktree: None,
                session: None,
                reason: None,
            },
            activity: None,
            elapsed: Duration::ZERO,
            started_at: Some(now - Duration::from_millis(1_900)),
            has_elapsed: true,
            ticking: true,
        }],
        merging: false,
        err: None,
    };
    assert_eq!(
        next_watch_wait(&snap, now),
        (Duration::from_millis(100), false)
    );

    // Active ticking task 500ms before next 1s boundary polls at 250ms.
    let mut snap2 = snap.clone();
    snap2.tasks[0].started_at = Some(now - Duration::from_millis(1_500));
    assert_eq!(next_watch_wait(&snap2, now), (WATCH_POLL_INTERVAL, true));

    // Frozen blocked task ignores elapsed boundary and polls at 250ms.
    let mut snap3 = snap.clone();
    snap3.tasks[0].info.status = "blocked".to_string();
    snap3.tasks[0].elapsed = Duration::from_millis(1_900);
    snap3.tasks[0].ticking = false;
    assert_eq!(next_watch_wait(&snap3, now), (WATCH_POLL_INTERVAL, true));
}

#[test]
fn render_watch_lines_ellipsization_styling_and_frame_format() {
    let now = UNIX_EPOCH + Duration::from_secs(1_775_037_610);
    let tmp = TempDir::new().unwrap();
    let home = fs::canonicalize(tmp.path()).unwrap();

    let snapshot = WatchSnapshot {
        tasks: vec![WatchedTask {
            info: StatusTaskEntry {
                number: 100,
                title: "A very long task title with \x1b[31mansi\x1b[0m and extra trailing words"
                    .to_string(),
                status: "active".to_string(),
                pid: Some(4242),
                worktree: Some(format!("{}/wt-\x1b]52;c;abc\x071", home.display())),
                session: Some(format!("{}/.pi/sess.jsonl", home.display())),
                reason: Some("line one\nline two".to_string()),
            },
            activity: Some(SessionActivity {
                description: "Implemented EX-100 on branch `task/ex-100-492215883` in commit `deadbeef` with extra trailing words.".to_string(),
                at: now - Duration::from_millis(1_500),
            }),
            elapsed: Duration::from_secs(60),
            started_at: Some(now - Duration::from_secs(65)),
            has_elapsed: true,
            ticking: true,
        }],
        merging: true,
        err: None,
    };

    let p = Presentation::new(true, None, Some("xterm-256color"), 60);
    let abbr = HomeAbbreviator::new(Some(&home));
    let lines = render_watch_lines(p, &abbr, "EX", 60, &snapshot, now);
    assert_eq!(
        lines[0],
        "🔄 \x1b[1;36mA local merge operation is in progress.\x1b[0m"
    );
    assert!(
        lines[1]
            .starts_with("\x1b[4mEX-100\x1b[0m  \x1b[36mactive\x1b[0m (2m5s, pid 4242)  \x1b[3m")
    );
    assert!(
        display_width(&plain(&lines[1])) <= 60,
        "headline exceeded 60 cols: {:?}",
        plain(&lines[1])
    );
    assert!(
        plain(&lines[1]).ends_with('…'),
        "expected ellipsized title: {:?}",
        plain(&lines[1])
    );
    assert_eq!(lines[2], "  Checkout: ~/wt-1");
    assert_eq!(lines[3], "  Session: ~/.pi/sess.jsonl");
    assert!(lines[4].starts_with("  Last activity (1.5s): Implemented EX-100"));
    assert!(lines[4].ends_with('…'));
    assert!(
        display_width(&lines[4]) <= 60,
        "activity line exceeded 60 cols: {:?}",
        lines[4]
    );
    assert_eq!(lines[5], "  line one");
    assert_eq!(lines[6], "line two");

    let frame = format_watch_frame(&lines);
    assert!(frame.starts_with("\x1b[?2026h\x1b[H"));
    assert!(frame.ends_with("\x1b[K\x1b[J\x1b[?2026l"));
    assert!(!frame.contains("tasks status (watching"));
}

#[test]
fn watch_status_with_clock_cadence_and_osc7501_transitions() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE").0;
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Watched task", "--body", "details"],
        CliOpts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    let t0 = UNIX_EPOCH + Duration::from_secs(1_775_037_600);
    let sess1 = write_session_fixture(
        &state_dir,
        1,
        &repo_dir,
        "refs/heads/task/example-1-a",
        t0,
        &[format!(
            "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"toolCall\",\"id\":\"c1\",\"name\":\"bash\",\"arguments\":{{\"command\":\"cargo test\"}}}}]}}}}",
            format_utc_rfc3339_nano(t0)
        )],
    );
    let mut rec = read_task_session(&state_dir, 1).unwrap().unwrap();
    rec.started_at = format_utc_rfc3339_nano(t0);
    rec.pid = Some(11111);
    write_task_session(&state_dir, 1, &rec).unwrap();

    let mut lock1 = Some(StateLock::try_exclusive(&run_lock_path(&state_dir, 1)).unwrap());

    let now = Cell::new(t0 + Duration::from_millis(1_400));
    let mut step = 0usize;
    let mut waits = Vec::new();
    let mut out = Vec::new();
    let mut ps = ProgramStatus::new(true, "/tmp/tmux-1", "xterm-256color");

    let pres = Presentation::new(true, Some("1"), Some("xterm-256color"), 100);
    let res = watch_status_with_clock(
        &repo_dir,
        &env,
        &mut out,
        pres,
        100,
        Some(&mut ps),
        || now.get(),
        |d| {
            waits.push(d);
            step += 1;
            match step {
                1 => {
                    // 1.4s -> 1.5s (100ms step).
                    now.set(now.get() + d);
                    WatchWaitEvent::Timeout
                }
                2 => {
                    // Jump to 29.9s.
                    now.set(t0 + Duration::from_millis(29_900));
                    WatchWaitEvent::Timeout
                }
                3 => {
                    // 29.9s -> 30.0s (100ms step).
                    now.set(now.get() + d);
                    WatchWaitEvent::Timeout
                }
                4..=6 => {
                    // 30.25s, 30.50s, 30.75s: unchanged "30s" frame -> deduplicated!
                    now.set(now.get() + d);
                    WatchWaitEvent::Timeout
                }
                7 => {
                    // Resize event forces redraw without polling.
                    WatchWaitEvent::Resized
                }
                8 => {
                    // Append finished tool result, then release run lock so task goes idle -> OSC 7501 done!
                    let mut body = fs::read_to_string(&sess1).unwrap();
                    body.push_str(&format!(
                        "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"toolResult\",\"toolCallId\":\"c1\",\"toolName\":\"bash\",\"content\":\"ok\"}}}}\n",
                        format_utc_rfc3339_nano(now.get())
                    ));
                    fs::write(&sess1, body).unwrap();
                    lock1.take();
                    now.set(now.get() + Duration::from_millis(300));
                    WatchWaitEvent::Timeout
                }
                _ => WatchWaitEvent::Interrupted(libc::SIGINT),
            }
        },
    );
    assert_eq!(res, Err(WatchError::Interrupted(libc::SIGINT)));

    // Verify adaptive waits: first three 100ms, next three 250ms, final idle 1000ms.
    assert_eq!(waits[0], Duration::from_millis(100));
    assert_eq!(waits[1], Duration::from_millis(100));
    assert_eq!(waits[2], Duration::from_millis(100));
    assert_eq!(waits[3], WATCH_POLL_INTERVAL);
    assert_eq!(waits[4], WATCH_POLL_INTERVAL);
    assert_eq!(waits[5], WATCH_POLL_INTERVAL);
    assert_eq!(*waits.last().unwrap(), WATCH_IDLE_POLL_INTERVAL);

    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with(WATCH_ENTER));
    assert!(text.ends_with(WATCH_LEAVE));
    assert!(text.contains("EXAMPLE-1  active (1s, pid 11111)  Watched task"));
    assert!(text.contains("  Last activity (1.4s): Running bash..."));
    assert!(text.contains("  Last activity (1.5s): Running bash..."));
    assert!(text.contains("  Last activity (29.9s): Running bash..."));
    assert!(text.contains("  Last activity (30s): Running bash..."));
    assert!(text.contains("No active runs, merges or blocked tasks."));

    // Verify OSC 7501 lifecycle: working -> done -> clear (and clear comes BEFORE WATCH_LEAVE).
    let idx_working = text.find("7501;state=working:").expect("missing working");
    let idx_done = text.find("7501;state=done:").expect("missing done");
    let idx_clear = text.find("7501;state=clear:").expect("missing clear");
    let idx_leave = text.rfind(WATCH_LEAVE).expect("missing leave");
    assert!(idx_working < idx_done && idx_done < idx_clear && idx_clear < idx_leave);

    // Direct WatchProgramStatus check: active -> blocked emits error.
    let mut tracker = WatchProgramStatus::new();
    let mut ps2 = ProgramStatus::new(true, "/tmp/tmux-1", "xterm-256color");
    let mut osc_buf = Vec::new();
    tracker.observe(
        &WatchSnapshot {
            tasks: vec![WatchedTask {
                info: StatusTaskEntry {
                    number: 7,
                    title: "T7".to_string(),
                    status: "active".to_string(),
                    pid: None,
                    worktree: None,
                    session: None,
                    reason: None,
                },
                activity: None,
                elapsed: Duration::ZERO,
                started_at: None,
                has_elapsed: false,
                ticking: false,
            }],
            merging: false,
            err: None,
        },
        &mut ps2,
        &mut osc_buf,
    );
    tracker.observe(
        &WatchSnapshot {
            tasks: vec![WatchedTask {
                info: StatusTaskEntry {
                    number: 7,
                    title: "T7".to_string(),
                    status: "blocked".to_string(),
                    pid: None,
                    worktree: None,
                    session: None,
                    reason: Some("failed".to_string()),
                },
                activity: None,
                elapsed: Duration::ZERO,
                started_at: None,
                has_elapsed: false,
                ticking: false,
            }],
            merging: false,
            err: None,
        },
        &mut ps2,
        &mut osc_buf,
    );
    tracker.close(&mut ps2, &mut osc_buf);
    let osc_text = String::from_utf8(osc_buf).unwrap();
    assert!(
        osc_text.contains("7501;state=working:")
            && osc_text.contains("7501;state=error:")
            && osc_text.contains("7501;state=clear:"),
        "expected working->error->clear, got: {osc_text:?}"
    );
}

#[test]
fn status_watch_validation_and_real_pty_sigint_clean_exit() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE").0;

    // Validation matrix for both `status` and `st`.
    for cmd in ["status", "st"] {
        let (code, _, err) = invoke(
            &repo_dir,
            &[cmd, "--json", "--watch"],
            CliOpts::styled_tty(tmp.path(), 80),
        );
        assert_eq!(code, 2, "{cmd} --json --watch");
        assert!(
            err.contains("--json and --watch are mutually exclusive"),
            "{err}"
        );

        // Piped.
        let (code, _, err) = invoke(&repo_dir, &[cmd, "--watch"], CliOpts::piped(tmp.path()));
        assert_eq!(code, 1);
        assert!(err.contains("requires an interactive terminal"), "{err}");

        // stdin not TTY.
        let mut no_stdin_tty = CliOpts::styled_tty(tmp.path(), 80);
        no_stdin_tty.stdin_is_tty = false;
        let (code, _, err) = invoke(&repo_dir, &[cmd, "--watch"], no_stdin_tty);
        assert_eq!(code, 1);
        assert!(err.contains("requires an interactive terminal"), "{err}");

        // stdout not TTY.
        let mut no_stdout_tty = CliOpts::styled_tty(tmp.path(), 80);
        no_stdout_tty.stdout_is_tty = false;
        let (code, _, err) = invoke(&repo_dir, &[cmd, "--watch"], no_stdout_tty);
        assert_eq!(code, 1);
        assert!(err.contains("requires an interactive terminal"), "{err}");

        // TERM=dumb.
        let mut dumb = CliOpts::styled_tty(tmp.path(), 80);
        dumb.term = Some("dumb");
        let (code, _, err) = invoke(&repo_dir, &[cmd, "--watch"], dumb);
        assert_eq!(code, 1);
        assert!(err.contains("requires an interactive terminal"), "{err}");

        // Help output mentions --watch and Ctrl-C.
        let (code, help, err) = invoke(&repo_dir, &[cmd, "--help"], CliOpts::piped(tmp.path()));
        assert_eq!(code, 0, "{err}");
        assert!(
            help.contains("--watch") && help.contains("Ctrl-C"),
            "{help}"
        );
    }

    // Real PTY subprocess test: run compiled `tasks status --watch`, wait for first
    // synchronized frame, send SIGINT, verify clean terminal restoration & exit 130.
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Live PTY task", "--body", "details"],
        CliOpts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    let fake_home = fs::canonicalize(tmp.path()).unwrap();
    let env = clean_env(&fake_home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    let now = SystemTime::now();
    write_session_fixture(
        &state_dir,
        1,
        &repo_dir,
        "refs/heads/task/example-1-a",
        now - Duration::from_secs(2),
        &[format!(
            "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"toolCall\",\"id\":\"c1\",\"name\":\"read\"}}]}}}}",
            format_utc_rfc3339_nano(now - Duration::from_secs(1))
        )],
    );
    let mut rec = read_task_session(&state_dir, 1).unwrap().unwrap();
    rec.started_at = format_utc_rfc3339_nano(now - Duration::from_secs(2));
    rec.pid = Some(22222);
    write_task_session(&state_dir, 1, &rec).unwrap();
    let _live = StateLock::try_exclusive(&run_lock_path(&state_dir, 1)).unwrap();

    let xdg = tmp.path().join("xdg");
    fs::create_dir_all(&xdg).unwrap();

    let run_pty_watch = |extra_env: &[(&str, &str)]| -> (Option<i32>, String, String) {
        let (mut master, slave) = open_pty_pair(24, 100, false);
        let slave_out = slave.try_clone().unwrap();
        let mut cmd = tasks_cmd(&repo_dir, &fake_home);
        cmd.args(["status", "--watch"])
            .env("XDG_CONFIG_HOME", &xdg)
            .env("TERM", "xterm-256color")
            .env("TMUX", "/tmp/tmux-1,1,0")
            .stdin(Stdio::from(slave))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::piped());
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn tasks status --watch");
        drop(cmd);

        let child_pid = child.id() as libc::pid_t;
        let reader = std::thread::spawn(move || {
            let mut captured = Vec::new();
            let mut buf = [0u8; 4096];
            let mut sent_sigint = false;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match master.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        captured.extend_from_slice(&buf[..n]);
                        if !sent_sigint {
                            let s = String::from_utf8_lossy(&captured);
                            if s.contains("\x1b[?2026l") {
                                sent_sigint = true;
                                let _ = send_signal(child_pid, libc::SIGINT);
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
                if Instant::now() > deadline {
                    let _ = send_signal(child_pid, libc::SIGKILL);
                    break;
                }
            }
            String::from_utf8_lossy(&captured).into_owned()
        });

        let mut stderr_text = String::new();
        if let Some(mut se) = child.stderr.take() {
            let _ = se.read_to_string(&mut stderr_text);
        }
        let status = child.wait().expect("wait child");
        let pty_out = reader.join().expect("join pty reader");
        (status.signal(), pty_out, stderr_text)
    };

    // With TMUX + default terminal.status=true -> emits working + clear, restores alt-screen, dies via SIGINT (WIFSIGNALED).
    let (sig, pty_out, pty_err) = run_pty_watch(&[]);
    assert_eq!(sig, Some(libc::SIGINT), "stderr={pty_err:?}");
    assert!(pty_err.is_empty(), "unexpected stderr: {pty_err:?}");
    assert!(
        pty_out.starts_with(WATCH_ENTER),
        "missing enter: {pty_out:?}"
    );
    assert!(pty_out.ends_with(WATCH_LEAVE), "missing leave: {pty_out:?}");
    assert!(pty_out.contains("\x1b[?2026h\x1b[H"));
    assert!(pty_out.contains("Live PTY task"));
    assert!(pty_out.contains("  Checkout: ~/repo"));
    assert!(pty_out.contains("  Last activity ("));
    assert!(pty_out.contains("Running read..."));
    assert!(
        pty_out.contains("7501;state=working:") && pty_out.contains("7501;state=clear:"),
        "expected OSC 7501 working+clear in PTY output: {pty_out:?}"
    );

    // With TASKS_TERMINAL_STATUS=off -> suppresses OSC 7501.
    let (sig, pty_off, pty_err) = run_pty_watch(&[("TASKS_TERMINAL_STATUS", "off")]);
    assert_eq!(sig, Some(libc::SIGINT), "stderr={pty_err:?}");
    assert!(
        !pty_off.contains("7501"),
        "expected no OSC 7501: {pty_off:?}"
    );
}

#[test]
fn status_partial_errors_corrupt_claim_and_locks() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE").0;

    for title in [
        "Valid active task",
        "Corrupt claim task",
        "Valid blocked task",
        "Corrupt lock task",
    ] {
        let (code, _, err) = invoke(
            &repo_dir,
            &["create", title, "--body", "details"],
            CliOpts::piped(tmp.path()),
        );
        assert_eq!(code, 0, "{err}");
    }

    set_task_status(&repo_dir, tmp.path(), 1, "active");
    set_task_status(&repo_dir, tmp.path(), 3, "blocked");

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    fs::create_dir_all(&state_dir).unwrap();

    // Task 1: valid active task with live run-1.lock and PID.
    let t0 = UNIX_EPOCH + Duration::from_secs(1_775_037_600);
    write_session_fixture(
        &state_dir,
        1,
        &repo_dir,
        "refs/heads/task/example-1-a",
        t0,
        &[],
    );
    let mut rec1 = read_task_session(&state_dir, 1).unwrap().unwrap();
    rec1.pid = Some(12345);
    write_task_session(&state_dir, 1, &rec1).unwrap();
    let _run_lock1 = StateLock::try_exclusive(&run_lock_path(&state_dir, 1)).unwrap();

    // Task 2: corrupt claim-2.json (invalid JSON).
    fs::write(state_dir.join("claim-2.json"), b"{not valid json").unwrap();

    // Task 3: valid blocked task with reason.
    write_task_session(
        &state_dir,
        3,
        &TaskSessionRecord {
            worktree: repo_dir.to_string_lossy().into_owned(),
            branch: "refs/heads/task/example-3-c".to_string(),
            reason: "waiting for input".to_string(),
            ..Default::default()
        },
    )
    .unwrap();

    // Task 4: corrupt lock (directory at run-4.lock triggers probe error).
    fs::create_dir(run_lock_path(&state_dir, 4)).unwrap();

    // Held merge.lock.
    let merge_lock = StateLock::try_exclusive(&state_dir.join("merge.lock")).unwrap();

    // Text `status` and `st`: emit merge banner + tasks 1 and 3 on stdout, both errors on stderr, exit 1.
    for cmd in ["status", "st"] {
        let (code, out, err) = invoke(&repo_dir, &[cmd], CliOpts::piped(tmp.path()));
        assert_eq!(
            code, 1,
            "{cmd} expected exit 1; stdout={out:?} stderr={err:?}"
        );
        assert!(
            out.contains("A local merge operation is in progress.\n"),
            "missing merge banner: {out:?}"
        );
        assert!(
            out.contains("EXAMPLE-1  active (pid 12345)  Valid active task\n"),
            "missing valid active task: {out:?}"
        );
        assert!(
            out.contains("EXAMPLE-3  blocked  Valid blocked task\n"),
            "missing valid blocked task: {out:?}"
        );
        assert!(
            out.contains("  waiting for input\n"),
            "missing blocked reason: {out:?}"
        );
        assert!(
            !out.contains("No active runs, merges or blocked tasks."),
            "must not print idle line: {out:?}"
        );
        assert!(err.starts_with("tasks: "), "stderr={err:?}");
        assert!(
            err.contains("claim-2.json"),
            "expected corrupt claim error in stderr: {err:?}"
        );
        assert!(
            err.contains("run-4.lock") || err.contains("not a regular file"),
            "expected lock error in stderr: {err:?}"
        );
    }

    // `status --json`: emit valid JSON with merging=true and tasks [1, 3], both errors on stderr, exit 1.
    let (code, json_out, err) =
        invoke(&repo_dir, &["status", "--json"], CliOpts::piped(tmp.path()));
    assert_eq!(
        code, 1,
        "expected exit 1; stdout={json_out:?} stderr={err:?}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&json_out)
        .unwrap_or_else(|e| panic!("expected valid JSON on stdout: {e}\n{json_out}"));
    assert_eq!(parsed["merging"], true);
    let tasks = parsed["tasks"].as_array().unwrap();
    let nums: Vec<u64> = tasks
        .iter()
        .map(|t| t["number"].as_u64().unwrap())
        .collect();
    assert_eq!(nums, vec![1, 3]);
    assert_eq!(tasks[0]["status"], "active");
    assert_eq!(tasks[0]["pid"], 12345);
    assert_eq!(tasks[1]["status"], "blocked");
    assert_eq!(tasks[1]["reason"], "waiting for input");
    assert!(err.starts_with("tasks: "), "stderr={err:?}");
    assert!(err.contains("claim-2.json"), "stderr={err:?}");
    assert!(
        err.contains("run-4.lock") || err.contains("not a regular file"),
        "stderr={err:?}"
    );

    // Now remove all valid active/blocked tasks and merge lock; replace merge.lock with a directory.
    // Idle line MUST be suppressed when errors exist, while `--json` still prints valid empty JSON.
    drop(merge_lock);
    drop(_run_lock1);
    set_task_status(&repo_dir, tmp.path(), 1, "open");
    set_task_status(&repo_dir, tmp.path(), 3, "open");
    fs::remove_file(state_dir.join("merge.lock")).unwrap();
    fs::create_dir(state_dir.join("merge.lock")).unwrap();

    let (code, out, err) = invoke(&repo_dir, &["status"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 1, "expected exit 1; stdout={out:?} stderr={err:?}");
    assert!(
        out.is_empty(),
        "expected empty stdout (idle line suppressed on error), got: {out:?}"
    );
    assert!(err.starts_with("tasks: "), "stderr={err:?}");
    assert!(err.contains("claim-2.json"), "stderr={err:?}");
    assert!(
        err.contains("merge.lock") || err.contains("not a regular file"),
        "stderr={err:?}"
    );

    let (code, json_out, err) =
        invoke(&repo_dir, &["status", "--json"], CliOpts::piped(tmp.path()));
    assert_eq!(
        code, 1,
        "expected exit 1; stdout={json_out:?} stderr={err:?}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&json_out)
        .unwrap_or_else(|e| panic!("expected valid JSON on stdout: {e}\n{json_out}"));
    assert_eq!(parsed["merging"], false);
    assert_eq!(parsed["tasks"].as_array().unwrap().len(), 0);
    assert!(err.contains("claim-2.json"), "stderr={err:?}");
}

#[test]
fn status_partial_errors_unrecognized_task_filenames() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE").0;

    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Valid blocked task", "--body", "details"],
        CliOpts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");
    set_task_status(&repo_dir, tmp.path(), 1, "blocked");

    let tasks_wt = repo_dir.join("tasks");
    // Add an unrecognized .md file in the live tasks worktree.
    fs::write(tasks_wt.join("notes.md"), "# Not a ticket\n").unwrap();

    // Live worktree: valid blocked task rendered alongside scan error (text + --json).
    let (code, out, err) = invoke(&repo_dir, &["status"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 1, "stdout={out:?} stderr={err:?}");
    assert!(
        out.contains("EXAMPLE-1  blocked  Valid blocked task\n"),
        "expected valid blocked task on stdout: {out:?}"
    );
    assert!(
        !out.contains("No active runs, merges or blocked tasks."),
        "must not print idle line: {out:?}"
    );
    assert!(
        err.contains("notes.md") && err.contains("expected 'EXAMPLE-<positive number> <title>.md'"),
        "expected unrecognized filename error in stderr: {err:?}"
    );

    let (code, json_out, err) =
        invoke(&repo_dir, &["status", "--json"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 1, "stdout={json_out:?} stderr={err:?}");
    let parsed: serde_json::Value = serde_json::from_str(&json_out)
        .unwrap_or_else(|e| panic!("expected valid JSON: {e}\n{json_out}"));
    assert_eq!(parsed["merging"], false);
    let tasks = parsed["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["number"], 1);
    assert_eq!(tasks[0]["status"], "blocked");
    assert!(
        err.contains("notes.md") && err.contains("expected 'EXAMPLE-<positive number> <title>.md'"),
        "stderr={err:?}"
    );

    // Commit notes.md onto refs/heads/tasks and remove the linked worktree to test
    // prospective (committed refs/heads/tasks) scan partial errors too.
    run_git(&tasks_wt, &["add", "notes.md"]);
    run_git(&tasks_wt, &["commit", "-m", "add stray note"]);
    run_git(&repo_dir, &["worktree", "remove", "--force", "tasks"]);
    assert!(!tasks_wt.exists());

    let (code, out, err) = invoke(&repo_dir, &["status"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 1, "prospective stdout={out:?} stderr={err:?}");
    assert!(
        out.contains("EXAMPLE-1  blocked  Valid blocked task\n"),
        "expected valid blocked task on stdout in prospective mode: {out:?}"
    );
    assert!(
        err.contains("notes.md") && err.contains("expected 'EXAMPLE-<positive number> <title>.md'"),
        "expected unrecognized filename error in prospective stderr: {err:?}"
    );

    let (code, json_out, err) =
        invoke(&repo_dir, &["status", "--json"], CliOpts::piped(tmp.path()));
    assert_eq!(
        code, 1,
        "prospective json stdout={json_out:?} stderr={err:?}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["tasks"][0]["number"], 1);
    assert!(
        err.contains("notes.md") && err.contains("expected 'EXAMPLE-<positive number> <title>.md'"),
        "stderr={err:?}"
    );

    // WatchStateCollector also preserves valid tasks alongside scan errors.
    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let mut collector = WatchStateCollector::new(repo_state_dir(&opened.common_dir));
    let snap = collector.collect(Some(&store), None, SystemTime::now());
    assert_eq!(snap.tasks.len(), 1);
    assert_eq!(snap.tasks[0].info.number, 1);
    assert!(
        snap.err
            .as_deref()
            .is_some_and(|e| e.contains("notes.md") && e.contains("EXAMPLE-<positive number>")),
        "expected watch snapshot error: {:?}",
        snap.err
    );
    collector.close();

    // With no active/blocked tasks and only an unrecognized .md file, text status suppresses the idle line.
    let tmp2 = TempDir::new().unwrap();
    let repo_dir2 = init_tasks_repo(&tmp2, "EXAMPLE").0;
    fs::write(repo_dir2.join("tasks/stray.md"), "# stray\n").unwrap();

    let (code, out, err) = invoke(&repo_dir2, &["status"], CliOpts::piped(tmp2.path()));
    assert_eq!(code, 1, "stdout={out:?} stderr={err:?}");
    assert!(
        out.is_empty(),
        "expected empty stdout when only scan error exists: {out:?}"
    );
    assert!(
        err.contains("stray.md") && err.contains("expected 'EXAMPLE-<positive number> <title>.md'"),
        "stderr={err:?}"
    );

    let (code, json_out, err) = invoke(
        &repo_dir2,
        &["status", "--json"],
        CliOpts::piped(tmp2.path()),
    );
    assert_eq!(code, 1, "stdout={json_out:?} stderr={err:?}");
    let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed["merging"], false);
    assert!(parsed["tasks"].as_array().unwrap().is_empty());
    assert!(err.contains("stray.md"), "stderr={err:?}");
}

#[test]
fn status_watch_preflight_order_outside_repo_and_uninitialized() {
    let tmp = TempDir::new().unwrap();

    // 1. Outside a Git repository: piped `status --watch` and `st --watch` report the
    //    Git repository error BEFORE checking TTY.
    let non_repo = tmp.path().join("not-a-repo");
    fs::create_dir(&non_repo).unwrap();
    for cmd in ["status", "st"] {
        let (code, out, err) = invoke(&non_repo, &[cmd, "--watch"], CliOpts::piped(tmp.path()));
        assert_eq!(code, 1, "{cmd} outside repo: out={out:?} err={err:?}");
        assert!(out.is_empty(), "{cmd} unexpected stdout: {out:?}");
        assert!(
            !err.contains("requires an interactive terminal"),
            "{cmd} outside repo must fail repo open before TTY check; got: {err:?}"
        );
        assert!(
            err.to_lowercase().contains("git repository"),
            "{cmd} outside repo expected git repository error; got: {err:?}"
        );
    }

    // 2. Inside a Git repository without `refs/heads/tasks`: piped `status --watch` and
    //    `st --watch` report the missing tasks branch error BEFORE checking TTY.
    let uninit_repo = tmp.path().join("uninit-repo");
    fs::create_dir(&uninit_repo).unwrap();
    run_git(&uninit_repo, &["init", "-b", "main"]);
    fs::write(uninit_repo.join("README.md"), "# Uninitialized\n").unwrap();
    run_git(&uninit_repo, &["add", "README.md"]);
    run_git(&uninit_repo, &["commit", "-m", "initial"]);

    for cmd in ["status", "st"] {
        let (code, out, err) = invoke(&uninit_repo, &[cmd, "--watch"], CliOpts::piped(tmp.path()));
        assert_eq!(code, 1, "{cmd} uninitialized: out={out:?} err={err:?}");
        assert!(out.is_empty(), "{cmd} unexpected stdout: {out:?}");
        assert!(
            !err.contains("requires an interactive terminal"),
            "{cmd} uninitialized repo must verify refs/heads/tasks before TTY check; got: {err:?}"
        );
        assert!(
            err.contains("local refs/heads/tasks is missing") && err.contains("tasks init"),
            "{cmd} uninitialized repo expected missing tasks branch error; got: {err:?}"
        );
    }

    // 3. Once initialized, piped `status --watch` reaches the interactive terminal check.
    let init_repo = init_tasks_repo(&tmp, "EXAMPLE").0;
    for cmd in ["status", "st"] {
        let (code, out, err) = invoke(&init_repo, &[cmd, "--watch"], CliOpts::piped(tmp.path()));
        assert_eq!(code, 1, "{cmd} initialized piped: out={out:?} err={err:?}");
        assert!(out.is_empty(), "{cmd} unexpected stdout: {out:?}");
        assert!(
            err.contains("`tasks status --watch` requires an interactive terminal"),
            "{cmd} initialized piped expected TTY error; got: {err:?}"
        );
    }
}

#[test]
fn status_fails_closed_when_state_dir_is_regular_file_with_zero_tasks() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "EXAMPLE").0;

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    if state_dir.exists() {
        fs::remove_dir_all(&state_dir).unwrap();
    }
    fs::write(&state_dir, b"not a directory\n").unwrap();

    // 1. `tasks status` fails closed with exit 1 even with 0 unarchived tasks.
    let (code, out, err) = invoke(&repo_dir, &["status"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 1, "status stdout={out:?} stderr={err:?}");
    assert!(
        out.is_empty(),
        "status should not print idle message on state dir error: {out:?}"
    );
    assert!(
        err.contains("task state must be a real directory"),
        "status expected state dir error, got: {err:?}"
    );

    // 2. `tasks status --json` fails closed with exit 1.
    let (code, json_out, err) =
        invoke(&repo_dir, &["status", "--json"], CliOpts::piped(tmp.path()));
    assert_eq!(code, 1, "status --json stdout={json_out:?} stderr={err:?}");
    let parsed: serde_json::Value = serde_json::from_str(&json_out).unwrap();
    assert_eq!(parsed["merging"], false);
    assert!(parsed["tasks"].as_array().unwrap().is_empty());
    assert!(
        err.contains("task state must be a real directory"),
        "status --json expected state dir error, got: {err:?}"
    );

    // 3. `WatchStateCollector` (used by `tasks status --watch`) also fails closed.
    let store = TaskStore::open(&opened, &env).unwrap();
    let mut collector = WatchStateCollector::new(state_dir);
    let snap = collector.collect(Some(&store), None, SystemTime::now());
    assert!(!snap.merging);
    assert!(snap.tasks.is_empty());
    assert!(
        snap.err
            .as_deref()
            .is_some_and(|e| e.contains("task state must be a real directory")),
        "expected watch snapshot state dir error, got: {:?}",
        snap.err
    );
    collector.close();
}

#[test]
fn watch_status_loop_renders_alt_screen_frame_with_blocked_task() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp, "TST").0;
    let (code, _, err) = invoke(
        &repo_dir,
        &["create", "Task One", "--body", "Details"],
        CliOpts::piped(tmp.path()),
    );
    assert_eq!(code, 0, "{err}");

    set_task_status(&repo_dir, tmp.path(), 1, "blocked");
    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: repo_dir.to_string_lossy().into_owned(),
            branch: "refs/heads/task/tst-1".to_string(),
            reason: "merge.ff=only: merge local main into the task branch, then retry".to_string(),
            ..Default::default()
        },
    )
    .unwrap();

    let mut watch_out = Vec::new();
    watch_status_loop(
        &repo_dir,
        &env,
        &mut watch_out,
        Duration::from_millis(1),
        Some(2),
    )
    .unwrap();
    let w_str = String::from_utf8_lossy(&watch_out);
    assert!(
        w_str.starts_with("\x1b[?1049h\x1b[?25l")
            && w_str.contains("\x1b[?2026h\x1b[H")
            && w_str.contains("\x1b[K\x1b[J\x1b[?2026l")
            && w_str.ends_with("\x1b[?25h\x1b[?1049l")
            && w_str.contains("TST-1  blocked  Task One")
            && w_str.contains("merge.ff=only: merge local main into the task branch, then retry")
            && !w_str.contains("tasks status (watching"),
        "unexpected watch output: {w_str:?}"
    );
}

#[test]
fn build_status_report_rejects_symlink_fifo_and_invalid_session_headers() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo_with(&tmp, "T", Some("main"), true).0;
    let env = clean_env(tmp.path());
    create_task_record(&repo_dir, &env, "T", 1, "Status session hardening", None);

    run_git(&repo_dir, &["branch", "task/t-1", "main"]);
    let wt_t1 = tmp.path().join("wt-t1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t1.to_str().unwrap(), "task/t-1"],
    );
    let other_wt = tmp.path().join("other-wt");
    fs::create_dir(&other_wt).unwrap();

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);

    let sess_home = tmp.path().join("pi-home");
    fs::create_dir_all(&sess_home).unwrap();
    let rec = prepare_pi_session(
        &state_dir,
        &repo_dir,
        &wt_t1,
        "refs/heads/task/t-1",
        1,
        Some(&sess_home),
        None,
    )
    .unwrap();
    let valid_session = std::path::PathBuf::from(&rec.session_file);
    let session_id = rec.session_id.clone().unwrap();
    let canonical_wt = fs::canonicalize(&wt_t1).unwrap();
    let activity_line = "{\"type\":\"message\",\"timestamp\":1700000010,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"toolCall\",\"id\":\"c1\",\"name\":\"bash\"}]}}\n";
    let mut valid_contents = fs::read_to_string(&valid_session).unwrap();
    valid_contents.push_str(activity_line);
    fs::write(&valid_session, &valid_contents).unwrap();

    let write_claim = |session_file: &Path, expected_id: Option<&str>| {
        let claim = TaskSessionRecord {
            worktree: canonical_wt.to_string_lossy().into_owned(),
            branch: "refs/heads/task/t-1".to_string(),
            session_id: expected_id.map(str::to_owned),
            session_file: session_file.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let bytes = serde_json::to_vec(&claim).unwrap();
        fs::write(state_dir.join("claim-1.json"), bytes).unwrap();
    };

    let mut collector = WatchStateCollector::new(state_dir.clone());
    let now = std::time::SystemTime::now();

    // 1. Positive control: valid regular session file with matching header reports activity.
    let snap = collector.collect(Some(&store), None, now);
    assert_eq!(snap.tasks.len(), 1);
    assert_eq!(
        snap.tasks[0]
            .activity
            .as_ref()
            .map(|a| a.description.as_str()),
        Some("Running bash...")
    );

    // 2. Symlinked session file is rejected (O_NOFOLLOW).
    let link_session = tmp.path().join("link-session.jsonl");
    symlink(&valid_session, &link_session).unwrap();
    write_claim(&link_session, Some(&session_id));
    let snap = collector.collect(Some(&store), None, now);
    assert_eq!(
        snap.tasks[0].activity, None,
        "symlinked session file must not be followed"
    );

    // 3. FIFO session file is rejected immediately without blocking (O_NONBLOCK + fstat).
    let fifo_session = tmp.path().join("fifo-session.jsonl");
    make_fifo(&fifo_session);
    write_claim(&fifo_session, Some(&session_id));
    let snap = collector.collect(Some(&store), None, now);
    assert_eq!(
        snap.tasks[0].activity, None,
        "FIFO session file must be rejected without blocking"
    );

    // 4. Session belonging to another worktree is rejected by validate_header.
    let wrong_wt_session = tmp.path().join("wrong-wt.jsonl");
    fs::write(
        &wrong_wt_session,
        format!(
            "{{\"type\":\"session\",\"id\":\"{session_id}\",\"cwd\":\"{}\"}}\n{activity_line}",
            other_wt.display()
        ),
    )
    .unwrap();
    write_claim(&wrong_wt_session, Some(&session_id));
    let snap = collector.collect(Some(&store), None, now);
    assert_eq!(
        snap.tasks[0].activity, None,
        "session for another worktree must be rejected"
    );

    // 5. Session with mismatched session_id is rejected by validate_header.
    let wrong_id_session = tmp.path().join("wrong-id.jsonl");
    fs::write(
        &wrong_id_session,
        format!(
            "{{\"type\":\"session\",\"id\":\"different-id\",\"cwd\":\"{}\"}}\n{activity_line}",
            canonical_wt.display()
        ),
    )
    .unwrap();
    write_claim(&wrong_id_session, Some(&session_id));
    let snap = collector.collect(Some(&store), None, now);
    assert_eq!(
        snap.tasks[0].activity, None,
        "session with mismatched session_id must be rejected"
    );

    // 6. Regular file without a valid session header is rejected before polling.
    let no_header_session = tmp.path().join("no-header.jsonl");
    fs::write(&no_header_session, activity_line).unwrap();
    write_claim(&no_header_session, Some(&session_id));
    let snap = collector.collect(Some(&store), None, now);
    assert_eq!(
        snap.tasks[0].activity, None,
        "session file missing valid header must be rejected"
    );
    collector.close();
}

#[test]
fn status_read_only_merge_probe_full_json_paths_and_metadata() {
    let tmp = TempDir::new().unwrap();
    let fake_home = fs::canonicalize(tmp.path()).unwrap();
    let repo_dir = fake_home.join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    let env = clean_env(&fake_home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, "ST", None, &test_sig_env(), true).unwrap();
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &fake_home,
        &["create", "Status check", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");

    // Remove state dir completely to prove `status` is strictly read-only!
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

    let (code, out, err) = invoke_cli(&repo_dir, &fake_home, &["status", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        !state_dir.exists(),
        "tasks status --json must not create state dir"
    );
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["merging"], false);

    // 2. When `merge.lock` IS held exclusively, `status --json` reports `merging: true`.
    let merge_lock = StateLock::try_exclusive(&state_dir.join("merge.lock")).unwrap();
    let (code, out, err) = invoke_cli(&repo_dir, &fake_home, &["status", "--json"]);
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
        None,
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
    let (code, json_out, err) = invoke_cli(&repo_dir, &fake_home, &["status", "--json"]);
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
    let (code, text_out, err) = invoke_cli(&repo_dir, &fake_home, &["status"]);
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
fn read_commands_reject_symlinked_state_dir() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let (repo_dir, home) = init_tasks_repo(&tmp, "SYM");
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &home,
        &["create", "Read path symlink check", "--body", "Details"],
    );
    assert_eq!(code, 0, "create failed: {err}");

    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let state_dir = repo_state_dir(&opened.common_dir);
    if state_dir.exists() {
        fs::remove_dir_all(&state_dir).unwrap();
    }

    // Populate an external directory with valid-looking claim/lock state and
    // point `<common_dir>/tasks` to it via a symlink.
    let outside = tmp.path().join("outside-state");
    fs::create_dir(&outside).unwrap();
    let fake_wt = tmp.path().join("fake-wt");
    fs::create_dir(&fake_wt).unwrap();
    let fake_session = outside.join("fake-session.jsonl");
    fs::write(
        &fake_session,
        format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"cwd\":\"{}\",\"timestamp\":\"2026-01-01T00:00:00Z\"}}\n",
            fake_wt.display()
        ),
    )
    .unwrap();
    write_task_session(
        &outside,
        1,
        &TaskSessionRecord {
            worktree: fake_wt.to_string_lossy().into_owned(),
            branch: "refs/heads/task/sym-1".to_string(),
            session_id: Some("s1".to_string()),
            session_file: fake_session.to_string_lossy().into_owned(),
            pid: Some(12345),
            ..Default::default()
        },
    )
    .unwrap();
    let _outside_run_lock = StateLock::try_exclusive(&run_lock_path(&outside, 1)).unwrap();
    let _outside_merge_lock = StateLock::try_exclusive(&outside.join("merge.lock")).unwrap();
    symlink(&outside, &state_dir).unwrap();

    // Direct helper must fail closed instead of reading claim-1.json through the symlink.
    assert_eq!(
        read_task_session(&state_dir, 1).unwrap_err(),
        "task state must be a real directory"
    );

    // Watch collector must fail closed and report no tasks / no merging.
    let mut collector = WatchStateCollector::new(state_dir.clone());
    let snap = collector.collect(Some(&store), None, SystemTime::now());
    assert!(!snap.merging);
    assert!(snap.tasks.is_empty());
    assert!(
        snap.err
            .as_deref()
            .is_some_and(|e| e.contains("task state must be a real directory")),
        "expected watch symlink rejection, got: {:?}",
        snap.err
    );
    collector.close();

    // Read-only CLI commands must fail closed with "task state must be a real directory".
    for args in [
        &["status"][..],
        &["status", "--json"][..],
        &["list"][..],
        &["list", "--verbose"][..],
        &["tail"][..],
        &["tail", "1"][..],
        &["worktree", "1"][..],
    ] {
        let (code, out, err) = invoke(&repo_dir, args, CliOpts::piped(&home));
        assert_eq!(
            code, 1,
            "{args:?} must fail when .git/tasks is a symlink (stdout={out:?} stderr={err:?})"
        );
        assert!(
            err.contains("task state must be a real directory"),
            "{args:?} stderr = {err:?}, want 'task state must be a real directory'"
        );
        if args != ["status", "--json"] {
            assert!(
                out.is_empty(),
                "{args:?} must not leak output through symlinked state dir: {out:?}"
            );
        }
    }

    // Dangling symlink `<common_dir>/tasks` must also fail closed on read paths.
    fs::remove_file(&state_dir).unwrap();
    symlink(tmp.path().join("does-not-exist"), &state_dir).unwrap();
    for args in [
        &["status"][..],
        &["list"][..],
        &["tail", "1"][..],
        &["worktree", "1"][..],
    ] {
        let (code, out, err) = invoke(&repo_dir, args, CliOpts::piped(&home));
        assert_eq!(
            code, 1,
            "{args:?} must fail on dangling .git/tasks symlink (stdout={out:?} stderr={err:?})"
        );
        assert!(
            err.contains("task state must be a real directory"),
            "{args:?} stderr = {err:?}, want 'task state must be a real directory'"
        );
        assert!(out.is_empty(), "{args:?} unexpected stdout: {out:?}");
    }
}
