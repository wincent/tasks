#![deny(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::Command;

use tasks::cli::{CliContext, run_cli};
use tasks::config::{UserConfig, parse_user_config};
use tasks::discovery::DiscoveryEnv;
use tasks::process::split_words;
use tasks::query::{QueryRecord, parse_query};
use tasks::signing::{parse_signing_policy, validate_armor};
use tasks::state::{LockError, StateLock, atomic_write};
use tasks::store::valid_status;
use tasks::tail::{
    ActivityTracker, open_validated_tail_session, render_entry, tail_session_file, validate_header,
};
use tasks::terminal::{ProgramStatus, plain};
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

fn invoke_cli(cwd: &Path, xdg: Option<&Path>, args: &[&str]) -> (i32, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut ctx = CliContext {
        cwd: cwd.to_path_buf(),
        env: DiscoveryEnv {
            home: Some(cwd.to_path_buf()),
            git_config_nosystem: true,
            ..Default::default()
        },
        sig_env: SignatureEnv {
            author_name: Some("Tester".into()),
            author_email: Some("tester@example.invalid".into()),
            committer_name: Some("Tester".into()),
            committer_email: Some("tester@example.invalid".into()),
            fallback_unix_secs: 1700000000,
            ..Default::default()
        },
        xdg_config_home: xdg.map(Path::to_path_buf),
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
    let code = run_cli(&argv, &mut ctx);
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

#[test]
fn test_phase1_foundation_packages() {
    // 1. terminal::plain (C0/C1/CSI/OSC/DCS + ESC ESC \) & ProgramStatus
    assert_eq!(
        plain("hello \x1b[31mred\x1b[0m\t\nworld"),
        "hello red\t\nworld"
    );
    assert_eq!(
        plain("a\x1b]0;evil\x07b\u{009b}31mc\x1bPtmux;\x1b\x1b\\d"),
        "abcd"
    );
    assert_eq!(plain("keep\x00drop\x7f\u{0085}ok"), "keepdropok");

    let mut ps = ProgramStatus::new(true, "/tmp/tmux-1", "xterm-256color");
    let mut buf = Vec::new();
    ps.working(&mut buf);
    assert!(String::from_utf8_lossy(&buf).contains("\x1bPtmux;\x1b\x1b]7501;state=working:"));
    buf.clear();
    ps.finish(&mut buf, true, false);
    assert!(String::from_utf8_lossy(&buf).contains("state=done:"));

    // 2. process::split_words
    assert_eq!(
        split_words("nvim -u 'my init.lua' \"a \\\"b\\\"\"").unwrap(),
        vec!["nvim", "-u", "my init.lua", "a \"b\""]
    );
    assert!(split_words("unterminated 'quote").is_err());

    // 3. state::StateLock + atomic_write
    let tmp = TempDir::new().unwrap();
    let lock_path = tmp.path().join("op.lock");
    let l1 = StateLock::try_exclusive(&lock_path).unwrap();
    assert!(matches!(
        StateLock::try_exclusive(&lock_path),
        Err(LockError::Busy)
    ));
    drop(l1);
    let _l2 = StateLock::try_exclusive(&lock_path).unwrap();
    let data_path = tmp.path().join("durable.txt");
    atomic_write(&data_path, b"persisted\n").unwrap();
    assert_eq!(fs::read_to_string(&data_path).unwrap(), "persisted\n");

    // 4. config YAML subset + alias thinking-level resolution
    let yaml =
        b"models:\n  aliases:\n    fast: provider/model-mini:low\nterminal:\n  status: off\n";
    let cfg: UserConfig = parse_user_config(yaml).unwrap();
    assert_eq!(cfg.resolve_model("fast"), "provider/model-mini:low");
    assert_eq!(cfg.resolve_model("fast:high"), "provider/model-mini:high");
    assert!(!cfg.resolve_terminal_status(None).unwrap());
    assert!(cfg.resolve_terminal_status(Some("on")).unwrap());
    assert!(parse_user_config(b"models:\n  aliases:\n    bad: \"a\x01b\"\n").is_err());

    // 5. query language (ADR-0004)
    let now = 1_700_000_000i64; // 2023-11-14T22:13:20Z
    let expr = parse_query(
        "status:open AND (title:\"rust\" OR NOT updated:<2023-11-01)",
        now,
        valid_status,
    )
    .unwrap();
    let r = QueryRecord {
        status: "open",
        title: "Port to Rust",
        updated_unix_secs: now - 3600,
    };
    assert!(expr.evaluate(&r, || Ok(r.updated_unix_secs)).unwrap());
    let expr_rel = parse_query("updated:>=7.days.ago", now, valid_status).unwrap();
    assert!(expr_rel.evaluate(&r, || Ok(now - 86_400)).unwrap());
    assert!(!expr_rel.evaluate(&r, || Ok(now - 10 * 86_400)).unwrap());

    // 6. signing policy & armor validation
    let policy = parse_signing_policy(&[], None).unwrap();
    assert!(!policy.sign && !policy.verify);
    let good_armor = "-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n-----END PGP SIGNATURE-----\n";
    validate_armor(good_armor, "openpgp").unwrap();
    assert!(validate_armor("not armor", "openpgp").is_err());
}

#[test]
fn test_tail_activity_tracker_and_renderer() {
    let tmp = TempDir::new().unwrap();
    let wt = tmp.path().join("wt");
    fs::create_dir(&wt).unwrap();
    let sess = tmp.path().join("session.jsonl");
    let header = format!(
        "{{\"type\":\"session\",\"id\":\"s-1\",\"cwd\":\"{}\"}}\n",
        wt.display()
    );
    let line1 = "{\"type\":\"message\",\"timestamp\":1700000010,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"toolCall\",\"id\":\"c1\",\"name\":\"bash\",\"arguments\":{\"command\":\"cargo test\"}}]}}\n";
    let line2 = "{\"type\":\"message\",\"timestamp\":1700000020,\"message\":{\"role\":\"toolResult\",\"toolCallId\":\"c1\",\"toolName\":\"bash\",\"content\":\"ok\"}}\n";
    fs::write(&sess, format!("{header}{line1}{line2}")).unwrap();

    validate_header(header.as_bytes(), &wt, Some("s-1")).unwrap();
    assert!(validate_header(header.as_bytes(), &wt, Some("other")).is_err());

    let f = fs::File::open(&sess).unwrap();
    let mut tracker = ActivityTracker::new(f, sess.clone()).unwrap();
    let act = tracker.poll(1700000030).unwrap().unwrap();
    assert_eq!(act.description, "Finished bash.");

    let val: serde_json::Value = serde_json::from_str(line1).unwrap();
    let rendered = render_entry(&val, false).unwrap();
    assert!(
        rendered.contains("[tool bash → cargo test]"),
        "got: {rendered}"
    );

    let (file, identity) = open_validated_tail_session(&sess, &wt, Some("s-1")).unwrap();
    let mut out = Vec::new();
    let mut diag = Vec::new();
    tail_session_file(
        file,
        identity,
        &sess,
        &wt,
        Some("s-1"),
        &mut out,
        &mut diag,
        false,
        false,
        None,
    )
    .unwrap();
    assert!(diag.is_empty());
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("[assistant] 1700000010\n[tool bash → cargo test]"),
        "got: {text}"
    );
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
    let env = DiscoveryEnv {
        home: Some(tmp.path().to_path_buf()),
        ..DiscoveryEnv::default()
    };
    let opened = tasks::discovery::open_fail_closed(
        &repo_dir,
        &env,
        &tasks::discovery::OpenHooks::default(),
    )
    .unwrap();
    let sig_env = SignatureEnv {
        author_name: Some("Test User".to_string()),
        author_email: Some("test@example.com".to_string()),
        committer_name: Some("Test User".to_string()),
        committer_email: Some("test@example.com".to_string()),
        fallback_unix_secs: 1_700_000_000,
        ..Default::default()
    };
    tasks::store::TaskStore::init(&opened, &env, "DEMO", None, &sig_env, false).unwrap();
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
