#![deny(unsafe_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use tasks::cli::workflow::{
    apply_cleanup, resolve_hooks_dir, run_cleanup, run_hook_if_present_streaming, watch_status_loop,
};
use tasks::cli::{CliContext, run_cli};
use tasks::config::{UserConfig, parse_user_config};
use tasks::discovery::{ConfigRecord, ConfigScope, DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::query::{QueryRecord, parse_query};
use tasks::signing::{parse_signing_policy, verify_merge_signature};
use tasks::state::{DurableBatch, StateLock};
use tasks::store::{
    TaskStore, parse_repo_config, valid_status, with_description, with_status, with_title,
};
use tasks::terminal::Presentation;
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
        fallback_unix_secs: 1700000000,
        ..Default::default()
    }
}

fn invoke_cli(cwd: &Path, args: &[&str], tty: bool) -> (i32, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut ctx = CliContext {
        cwd: cwd.to_path_buf(),
        env: clean_env(cwd),
        sig_env: test_sig_env(),
        xdg_config_home: None,
        stdin_is_tty: tty,
        stdout_is_tty: tty,
        stderr_is_tty: tty,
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
fn test_signing_verify_merge_gpg_and_ssh_policies() {
    let tmp = TempDir::new().unwrap();
    // Create fake GPG script that emits controlled [GNUPG:] status lines.
    let fake_gpg = tmp.path().join("fake-gpg.sh");
    let make_gpg = |body: &str| {
        fs::write(&fake_gpg, format!("#!/bin/sh\ncat >/dev/null\n{body}\n")).unwrap();
        fs::set_permissions(&fake_gpg, fs::Permissions::from_mode(0o755)).unwrap();
    };

    let sig = b"-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n-----END PGP SIGNATURE-----\n";
    let payload = b"tree 0000000000000000000000000000000000000000\ncommitter Test <t@e> 1700000000 +0000\n\nmsg\n";

    let records = vec![
        ConfigRecord {
            key: "merge.verifysignatures".into(),
            value: Some("true".into()),
            origin: None,
            scope: ConfigScope::Local,
        },
        ConfigRecord {
            key: "gpg.program".into(),
            value: Some(fake_gpg.to_string_lossy().into_owned()),
            origin: None,
            scope: ConfigScope::Local,
        },
        ConfigRecord {
            key: "gpg.mintrustlevel".into(),
            value: Some("fully".into()),
            origin: None,
            scope: ConfigScope::Local,
        },
    ];
    let policy = parse_signing_policy(&records, Some(tmp.path())).unwrap();
    assert!(policy.verify && policy.minimum_trust == 3);

    // 1. GOODSIG + VALIDSIG + TRUST_ULTIMATE -> OK!
    make_gpg(
        "printf '[GNUPG:] GOODSIG 1234 Test\\n[GNUPG:] VALIDSIG 1234\\n[GNUPG:] TRUST_ULTIMATE 0 pgp\\n'",
    );
    verify_merge_signature(&policy, payload, sig, tmp.path(), None).unwrap();

    // 2. TRUST_MARGINAL below `fully` -> rejected!
    make_gpg(
        "printf '[GNUPG:] GOODSIG 1234 Test\\n[GNUPG:] VALIDSIG 1234\\n[GNUPG:] TRUST_MARGINAL 0 pgp\\n'",
    );
    let err = verify_merge_signature(&policy, payload, sig, tmp.path(), None).unwrap_err();
    assert!(err.contains("below fully"), "got: {err}");

    // 3. Duplicate TRUST line -> rejected!
    make_gpg(
        "printf '[GNUPG:] GOODSIG 1234 Test\\n[GNUPG:] VALIDSIG 1234\\n[GNUPG:] TRUST_ULTIMATE 0 pgp\\n[GNUPG:] TRUST_NEVER 0 pgp\\n'",
    );
    let err = verify_merge_signature(&policy, payload, sig, tmp.path(), None).unwrap_err();
    assert!(err.contains("duplicate"), "got: {err}");

    // 4. Missing VALIDSIG or EXPSIG -> rejected!
    make_gpg(
        "printf '[GNUPG:] EXPSIG 1234 Test\\n[GNUPG:] VALIDSIG 1234\\n[GNUPG:] TRUST_ULTIMATE 0 pgp\\n'",
    );
    assert!(verify_merge_signature(&policy, payload, sig, tmp.path(), None).is_err());

    // 5. SSH verification with fake ssh-keygen (including missing revocation warning & epoch-0 timestamp!)
    let fake_ssh = tmp.path().join("fake-ssh-keygen.sh");
    fs::write(
        &fake_ssh,
        "#!/bin/sh\nif [ \"$2\" = \"find-principals\" ]; then echo 'alice@example.invalid'; exit 0; fi\ncat >/dev/null\necho 'Good \"git\" signature for alice@example.invalid with ED25519 key SHA256:abc'\n",
    )
    .unwrap();
    fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();

    let allowed = tmp.path().join("allowed_signers");
    fs::write(&allowed, "alice@example.invalid ssh-ed25519 AAAA\n").unwrap();
    let ssh_records = vec![
        ConfigRecord {
            key: "merge.verifysignatures".into(),
            value: Some("true".into()),
            origin: None,
            scope: ConfigScope::Local,
        },
        ConfigRecord {
            key: "gpg.ssh.program".into(),
            value: Some(fake_ssh.to_string_lossy().into_owned()),
            origin: None,
            scope: ConfigScope::Local,
        },
        ConfigRecord {
            key: "gpg.ssh.allowedsignersfile".into(),
            value: Some(allowed.to_string_lossy().into_owned()),
            origin: None,
            scope: ConfigScope::Local,
        },
        ConfigRecord {
            key: "gpg.ssh.revocationfile".into(),
            value: Some(
                tmp.path()
                    .join("missing-revocations")
                    .to_string_lossy()
                    .into_owned(),
            ),
            origin: None,
            scope: ConfigScope::Local,
        },
    ];
    let ssh_policy = parse_signing_policy(&ssh_records, Some(tmp.path())).unwrap();
    let ssh_sig = b"-----BEGIN SSH SIGNATURE-----\n\nQUJDRA==\n-----END SSH SIGNATURE-----\n";
    let epoch0_payload =
        b"tree 0000000000000000000000000000000000000000\ncommitter Test <t@e> 0 +0000\n\nmsg\n";
    let mut diag = Vec::new();
    verify_merge_signature(
        &ssh_policy,
        epoch0_payload,
        ssh_sig,
        tmp.path(),
        Some(&mut diag),
    )
    .unwrap();
    assert!(String::from_utf8_lossy(&diag).contains("revocation file configured but not found"));
}

#[test]
fn test_config_yaml_edge_cases_and_roundtrip() {
    let raw = b"# comment\nmodels:\n  aliases:\n    'sonnet': \"anthropic/claude:high\" # trailing\n    fast: provider/mini\nterminal:\n  status: true\n";
    let cfg: UserConfig = parse_user_config(raw).unwrap();
    assert_eq!(cfg.model_aliases["sonnet"], "anthropic/claude:high");
    assert_eq!(cfg.model_aliases["fast"], "provider/mini");
    assert_eq!(cfg.terminal_status, Some(true));
    let formatted = cfg.format_yaml();
    let reparsed = parse_user_config(formatted.as_bytes()).unwrap();
    assert_eq!(cfg, reparsed);

    // Reject tabs, unknown keys, duplicate keys, sequences, flow collections, control chars!
    for bad in [
        "models:\n\taliases:\n",
        "unknown: 1\n",
        "models:\n  aliases:\n    a: 1\n    a: 2\n",
        "models:\n  - item\n",
        "models: {}\n",
        "models:\n  aliases:\n    bad:name: val\n",
        "terminal:\n  status: maybe\n",
        "---\nmodels:\n",
    ] {
        assert!(
            parse_user_config(bad.as_bytes()).is_err(),
            "should reject: {bad:?}"
        );
    }

    // Reject malformed non-ASCII UTF-8 hex escapes without panicking on UTF-8 char boundaries.
    for bad_hex in [
        "models:\n  aliases:\n    fast: \"\\x€\"\n",
        "models:\n  aliases:\n    fast: \"\\xaé\"\n",
        "models:\n  aliases:\n    fast: \"\\u€€\"\n",
        "models:\n  aliases:\n    fast: \"\\u12éa\"\n",
        "models:\n  aliases:\n    fast: \"\\U€€€\"\n",
        "models:\n  aliases:\n    fast: \"\\x+1\"\n",
    ] {
        let err = parse_user_config(bad_hex.as_bytes()).unwrap_err();
        assert!(
            err.contains("invalid hex escape sequence"),
            "unexpected error for {bad_hex:?}: {err}"
        );
    }
    let hex_ok =
        parse_user_config(b"models:\n  aliases:\n    fast: \"\\x41\\u0042\\U00000043\"\n").unwrap();
    assert_eq!(hex_ok.model_aliases["fast"], "ABC");
}

#[test]
fn test_query_grammar_precedence_dates_and_errors() {
    let now = 1_700_000_000i64; // 2023-11-14T22:13:20Z
    let r_open = QueryRecord {
        status: "open",
        title: "Alpha Beta",
        updated_unix_secs: now,
    };
    let r_closed = QueryRecord {
        status: "closed",
        title: "Gamma",
        updated_unix_secs: now - 40 * 86_400,
    };

    // Precedence: NOT > AND > OR
    let e = parse_query(
        "status:closed OR status:open AND NOT title:gamma",
        now,
        valid_status,
    )
    .unwrap();
    assert!(
        e.evaluate(&r_open, || Ok(r_open.updated_unix_secs))
            .unwrap()
    );
    assert!(
        e.evaluate(&r_closed, || Ok(r_closed.updated_unix_secs))
            .unwrap()
    );

    // Calendar & relative dates (today, yesterday, YYYY, YYYY-MM, YYYY-MM-DD, unquoted N days ago)
    let e_today = parse_query("updated:today", now, valid_status).unwrap();
    assert!(e_today.evaluate(&r_open, || Ok(now)).unwrap());
    assert!(
        !e_today
            .evaluate(&r_closed, || Ok(r_closed.updated_unix_secs))
            .unwrap()
    );

    let e_unquoted_rel = parse_query("updated:>= 10 days ago", now, valid_status).unwrap();
    assert!(
        e_unquoted_rel
            .evaluate(&r_open, || Ok(now - 2 * 86_400))
            .unwrap()
    );
    assert!(
        !e_unquoted_rel
            .evaluate(&r_closed, || Ok(now - 20 * 86_400))
            .unwrap()
    );

    let e_year = parse_query("updated:2023", now, valid_status).unwrap();
    assert!(e_year.evaluate(&r_open, || Ok(now)).unwrap());

    // Syntax errors
    assert!(parse_query("bogus:val", now, valid_status).is_err());
    assert!(parse_query("status:invalid", now, valid_status).is_err());
    assert!(parse_query("title:\"unterminated", now, valid_status).is_err());
    assert!(parse_query("(status:open", now, valid_status).is_err());
}

#[test]
fn test_store_fenced_description_crlf_history_independence_and_hooks() {
    // 1. Fenced code block containing `## NotASection` inside `with_description` + CRLF preservation!
    let doc = "# DEMO-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\n```md\r\n## Inside Fence\r\n```\r\n\r\n## Comment (2025-01-01T00:00:00Z)\r\n\r\nKeep me.\r\n";
    let updated = with_description(doc, "New body\nline 2").unwrap();
    assert!(updated.contains("New body\r\nline 2\r\n\r\n## Comment (2025-01-01T00:00:00Z)"));
    assert!(!updated.contains("Inside Fence"));

    let renamed = with_title(&updated, "DEMO-1", "New/Title").unwrap();
    assert!(renamed.starts_with("# DEMO-1: New/Title\r\n"));
    let closed = with_status(&renamed, "closed").unwrap();
    assert!(closed.contains("Status: closed\r\n"));

    // 2. `.tasks.yml` rejects `default_target_branch: task/foo` and control chars
    assert!(parse_repo_config(b"prefix: DEMO\ndefault_target_branch: task/bad\n").is_err());
    assert!(parse_repo_config(b"prefix: DEMO\n# bad\x01comment\n").is_err());
    let valid_cfg = parse_repo_config(b"prefix: DEMO\ndefault_target_branch: develop\n").unwrap();
    assert_eq!(valid_cfg.default_target_branch, "develop");

    // 3. History independence check rejects contaminated `refs/heads/tasks` sharing ancestry with `main`!
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join(".tasks.yml"), "prefix: BAD\n").unwrap();
    run_git(&repo_dir, &["add", ".tasks.yml"]);
    run_git(&repo_dir, &["commit", "-m", "shared-root"]);
    run_git(&repo_dir, &["branch", "tasks", "main"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let err = TaskStore::open(&opened, &env).err().unwrap();
    assert!(
        err.contains("orphan"),
        "expected orphan history rejection, got: {err}"
    );

    // 4. Empty `core.hooksPath` disables hooks (ADR-0008)!
    run_git(&repo_dir, &["config", "core.hooksPath", ""]);
    let opened2 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    assert_eq!(resolve_hooks_dir(&opened2, &env).unwrap(), None);
    run_hook_if_present_streaming(&opened2, &env, "post-merge", &["0"], &mut Vec::new()).unwrap();

    // 5. DurableBatch + Shared/Exclusive locks
    let mut batch = DurableBatch::default();
    batch
        .atomic_write(&tmp.path().join("b1.txt"), b"one")
        .unwrap();
    batch
        .atomic_write(&tmp.path().join("b2.txt"), b"two")
        .unwrap();
    batch.sync_directories().unwrap();
    let lp = tmp.path().join("shared.lock");
    let s1 = StateLock::try_shared(&lp).unwrap();
    let s2 = StateLock::try_shared(&lp).unwrap();
    assert!(StateLock::try_exclusive(&lp).is_err());
    drop(s1);
    drop(s2);
    assert!(StateLock::acquire_with_timeout(&lp, Duration::from_millis(50)).is_ok());
}

#[test]
fn test_merge_ff_only_verify_signatures_watch_and_cleanup_cwd_guard() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("base.txt"), "base\n").unwrap();
    run_git(&repo_dir, &["add", "base.txt"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    let env = DiscoveryEnv {
        home: Some(tmp.path().to_path_buf()),
        ..DiscoveryEnv::default()
    };
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, "TST", None, &test_sig_env(), true).unwrap();
    drop(opened);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &["create", "Task One", "--body", "Details"],
        false,
    );
    assert_eq!(code, 0, "{err}");

    // Create diverged task branch `task/tst-1` and advance `main`.
    run_git(&repo_dir, &["branch", "task/tst-1", "main"]);
    let wt_dir = tmp.path().join("wt-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_dir.to_str().unwrap(), "task/tst-1"],
    );
    fs::write(wt_dir.join("task.txt"), "work\n").unwrap();
    run_git(&wt_dir, &["add", "task.txt"]);
    run_git(&wt_dir, &["commit", "-m", "task work"]);
    fs::write(repo_dir.join("main.txt"), "main\n").unwrap();
    run_git(&repo_dir, &["add", "main.txt"]);
    run_git(&repo_dir, &["commit", "-m", "advance main"]);

    // 1. `merge.verifySignatures = true` refuses unsigned task tip!
    run_git(&repo_dir, &["config", "merge.verifySignatures", "true"]);
    let (code, _, err) = invoke_cli(&repo_dir, &["merge", "1"], false);
    assert_eq!(code, 1);
    assert!(err.contains("not signed"), "got: {err}");
    run_git(&repo_dir, &["config", "--unset", "merge.verifySignatures"]);

    // 2. `merge.ff = ONLY` (case-insensitive) refuses diverged merge!
    run_git(&repo_dir, &["config", "merge.ff", "ONLY"]);
    let (code, _, err) = invoke_cli(&repo_dir, &["merge", "1"], false);
    assert_eq!(code, 1);
    assert!(err.contains("merge.ff=only"), "got: {err}");
    run_git(&repo_dir, &["config", "merge.ff", "true"]);

    // 3. `status --watch` bounded loop renders synchronized alt-screen frames without artificial header
    //    and displays the blocked task created by the failed `merge.ff=only` attempt!
    let mut watch_out = Vec::new();
    let env = clean_env(&repo_dir);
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

    // Rejects `--json --watch` (usage error exit code 2) and non-TTY `--watch`!
    let (code, _, err) = invoke_cli(&repo_dir, &["status", "--json", "--watch"], true);
    assert_eq!(code, 2);
    assert!(err.contains("mutually exclusive"), "got: {err}");
    let (code, _, err) = invoke_cli(&repo_dir, &["status", "--watch"], false);
    assert_eq!(code, 1);
    assert!(err.contains("interactive terminal"));

    // 4. `cleanup` refuses removing a worktree while cwd is inside it!
    // Make a clean fast-forwardable branch `task/tst-2` whose worktree is still present.
    let (code, _, _) = invoke_cli(
        &repo_dir,
        &["create", "Task Two", "--body", "Details"],
        false,
    );
    assert_eq!(code, 0);
    run_git(&repo_dir, &["branch", "task/tst-2", "main"]);
    let wt2 = tmp.path().join("wt-2");
    run_git(
        &repo_dir,
        &["worktree", "add", wt2.to_str().unwrap(), "task/tst-2"],
    );
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let mut preview_out = Vec::new();
    let preview_removals = run_cleanup(
        &repo_dir,
        &opened,
        &env,
        &store.config.prefix,
        Some(2),
        false,
        &test_sig_env(),
        &mut preview_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let preview_str = String::from_utf8(preview_out).unwrap();
    assert_eq!(preview_removals, 2, "got: {preview_str}");
    assert!(
        preview_str.contains("Would remove branch task/tst-2"),
        "got: {preview_str}"
    );
    let mut out_buf = Vec::new();
    apply_cleanup(
        &wt2,
        &opened,
        &env,
        &store.config.prefix,
        Some(2),
        &test_sig_env(),
        &mut out_buf,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let out_str = String::from_utf8(out_buf).unwrap();
    assert!(
        out_str.contains("current directory is inside this checkout"),
        "got: {out_str}"
    );
    assert!(
        out_str.contains("Keep branch task/tst-2: still checked out at"),
        "got: {out_str}"
    );
    assert!(wt2.exists(), "worktree must be kept when cwd is inside it");

    // Running cleanup preview prints Go-format `Would remove` lines (and prints the
    // `--apply` hint to stderr only on a TTY).
    let (code, out, err) = invoke_cli(&repo_dir, &["cleanup", "2"], false);
    assert_eq!(code, 0);
    assert!(
        out.contains("Would remove branch task/tst-2"),
        "expected Go preview output, got: {out}"
    );
    assert!(
        err.is_empty(),
        "piped cleanup preview must not emit TTY hint, got: {err}"
    );
    let (code_tty, out_tty, err_tty) = invoke_cli(&repo_dir, &["cleanup", "2"], true);
    assert_eq!(code_tty, 0);
    assert!(out_tty.contains("Would remove branch task/tst-2"));
    assert!(
        err_tty.contains("Run `tasks cleanup --apply` to perform removals."),
        "expected --apply hint on TTY stderr, got: {err_tty}"
    );
}

#[test]
fn test_critical_fixes_diverged_signed_merge_uncommitted_filter_cleanup_toctou_xdg_and_concurrency()
{
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("base.txt"), "base\n").unwrap();
    run_git(&repo_dir, &["add", "base.txt"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    let env = DiscoveryEnv {
        home: Some(tmp.path().to_path_buf()),
        ..DiscoveryEnv::default()
    };
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, "FIX", None, &test_sig_env(), true).unwrap();
    drop(opened);
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &["create", "Diverged merge", "--body", "Body"],
        false,
    );
    assert_eq!(code, 0, "{err}");

    // 1. Critical #1 + #3: Diverged 3-way `tasks merge` with `commit.gpgsign = true` + `git fsck --strict`!
    run_git(&repo_dir, &["branch", "task/fix-1", "main"]);
    let wt1 = tmp.path().join("wt-fix-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt1.to_str().unwrap(), "task/fix-1"],
    );
    fs::write(wt1.join("side.txt"), "from-task\n").unwrap();
    run_git(&wt1, &["add", "side.txt"]);
    run_git(&wt1, &["commit", "-m", "task side"]);

    // Advance main so merge MUST create a brand-new 3-way tree & 2-parent merge commit!
    fs::write(repo_dir.join("main-only.txt"), "from-main\n").unwrap();
    run_git(&repo_dir, &["add", "main-only.txt"]);
    run_git(&repo_dir, &["commit", "-m", "main side"]);

    // Configure fake GPG signer so we prove `merge_task` actually signs 3-way merge commits!
    let fake_gpg = tmp.path().join("fake-gpg-sign.sh");
    fs::write(
        &fake_gpg,
        "#!/bin/sh\ncat >/dev/null\nprintf '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 AAAA\\n' >&2\nprintf -- '-----BEGIN PGP SIGNATURE-----\\n\\nQUJDRA==\\n-----END PGP SIGNATURE-----\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&fake_gpg, fs::Permissions::from_mode(0o755)).unwrap();
    run_git(&repo_dir, &["config", "commit.gpgsign", "true"]);
    run_git(
        &repo_dir,
        &["config", "gpg.program", fake_gpg.to_str().unwrap()],
    );

    let (code, out, err) = invoke_cli(&repo_dir, &["merge", "1"], false);
    assert_eq!(code, 0, "diverged signed 3-way merge failed: {err}");
    assert!(
        out.contains("FIX-1 (Diverged merge) merged into local main."),
        "got: {out}"
    );
    assert!(repo_dir.join("side.txt").exists());
    assert!(repo_dir.join("main-only.txt").exists());
    let head_obj = run_git(&repo_dir, &["cat-file", "-p", "HEAD"]);
    assert!(
        head_obj.contains("gpgsig "),
        "merge commit was not signed:\n{head_obj}"
    );
    run_git(&repo_dir, &["fsck", "--strict"]);
    run_git(&repo_dir, &["config", "--unset", "commit.gpgsign"]);

    // 2. Critical #2: Uncommitted worktree `.gitattributes` clean filter MUST be refused in `status`!
    let marker = tmp.path().join("filter-ran");
    run_git(
        &repo_dir,
        &[
            "config",
            "filter.trap.clean",
            &format!("touch {}", marker.display()),
        ],
    );
    fs::write(repo_dir.join(".gitattributes"), "base.txt filter=trap\n").unwrap();
    fs::write(repo_dir.join("base.txt"), "dirty-content\n").unwrap();
    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let status_err = tasks::inspect::status_and_index_audit(&opened, false, None).unwrap_err();
    assert!(
        status_err.contains("external filter"),
        "expected external filter refusal for uncommitted .gitattributes, got: {status_err}"
    );
    assert!(!marker.exists(), "external clean filter executed!");
    fs::remove_file(repo_dir.join(".gitattributes")).unwrap();
    fs::write(repo_dir.join("base.txt"), "base\n").unwrap();
    run_git(&repo_dir, &["config", "--unset", "filter.trap.clean"]);

    // 3. Critical #4: `create --topic task/...` is rejected, while cleanup still protects
    // any pre-existing committed ticket with `Topic: task/<id>` AND refuses TOCTOU new commit between preview & apply!
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &[
            "create",
            "Child on task/fix-1",
            "--topic",
            "task/fix-1",
            "--body",
            "Body",
        ],
        false,
    );
    assert_eq!(
        code, 2,
        "reserved task/ topic should fail with exit 2: {err}"
    );
    assert!(err.contains("reserved task/"), "got: {err}");
    // Commit a ticket directly to the tasks branch recording `Topic: task/fix-1`.
    let tasks_wt = repo_dir.join("tasks");
    fs::write(
        tasks_wt.join("FIX-2 Child on task\u{2215}fix-1.md"),
        "# FIX-2: Child on task/fix-1\n\nStatus: open\nTopic: task/fix-1\n\n## Description\n\nBody\n",
    )
    .unwrap();
    run_git(&tasks_wt, &["add", "FIX-2 Child on task\u{2215}fix-1.md"]);
    run_git(&tasks_wt, &["commit", "-m", "add child topic task"]);
    let opened2 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store2 = TaskStore::open(&opened2, &env).unwrap();
    let mut protected_out = Vec::new();
    let protected_removals = run_cleanup(
        &repo_dir,
        &opened2,
        &env,
        &store2.config.prefix,
        Some(1),
        false,
        &test_sig_env(),
        &mut protected_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let protected_str = String::from_utf8(protected_out).unwrap();
    assert_eq!(
        protected_removals, 0,
        "branch referenced as Topic: must not be eligible for cleanup! got: {protected_str}"
    );
    assert!(
        protected_str.contains("branch is the recorded destination for FIX-2"),
        "got: {protected_str}"
    );

    // Create task 3 with an integrated branch, preview it, then advance task/fix-3 BEFORE apply -> MUST refuse!
    let (code, _, err) = invoke_cli(
        &repo_dir,
        &["create", "TOCTOU branch", "--body", "Body"],
        false,
    );
    assert_eq!(code, 0, "{err}");
    run_git(&repo_dir, &["branch", "task/fix-3", "main"]);
    let opened3 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store3 = TaskStore::open(&opened3, &env).unwrap();
    let mut preview3_out = Vec::new();
    let preview3_removals = run_cleanup(
        &repo_dir,
        &opened3,
        &env,
        &store3.config.prefix,
        Some(3),
        false,
        &test_sig_env(),
        &mut preview3_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let preview3_str = String::from_utf8(preview3_out).unwrap();
    assert_eq!(preview3_removals, 1, "got: {preview3_str}");
    assert!(
        preview3_str.contains("Would remove branch task/fix-3"),
        "got: {preview3_str}"
    );
    // Advance `task/fix-3` with unmerged work between preview and apply!
    let wt3 = tmp.path().join("wt-fix-3");
    run_git(
        &repo_dir,
        &["worktree", "add", wt3.to_str().unwrap(), "task/fix-3"],
    );
    fs::write(wt3.join("unmerged.txt"), "precious\n").unwrap();
    run_git(&wt3, &["add", "unmerged.txt"]);
    run_git(&wt3, &["commit", "-m", "new work after preview"]);
    let mut out_buf = Vec::new();
    apply_cleanup(
        &repo_dir,
        &opened3,
        &env,
        &store3.config.prefix,
        Some(3),
        &test_sig_env(),
        &mut out_buf,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let toctou_out = String::from_utf8(out_buf).unwrap();
    assert!(
        toctou_out.contains("Keep branch task/fix-3: branch is not merged into local main"),
        "expected TOCTOU Keep refusal, got: {toctou_out}"
    );
    assert!(
        tasks::inspect::reference_exact(&opened3, "refs/heads/task/fix-3").is_ok(),
        "branch with unmerged work was deleted!"
    );

    // 4. High #7 & #8: XDG Git config (`~/.config/git/config`) supplies user identity & commit.gpgsign!
    let xdg_home = tmp.path().join("fake-home");
    fs::create_dir_all(xdg_home.join(".config/git")).unwrap();
    fs::write(
        xdg_home.join(".config/git/config"),
        "[user]\n\tname = XDG User\n\temail = xdg@example.invalid\n",
    )
    .unwrap();
    let xdg_env = tasks::discovery::DiscoveryEnv {
        home: Some(xdg_home),
        git_config_nosystem: true,
        ..Default::default()
    };
    let xdg_open = open_fail_closed(&repo_dir, &xdg_env, &OpenHooks::default()).unwrap();
    let resolved = tasks::transactions::branch_signatures(
        &xdg_open,
        &xdg_env,
        "refs/heads/tasks",
        &SignatureEnv {
            fallback_unix_secs: 1700000000,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(resolved.author.name, "XDG User");
    assert_eq!(resolved.author.email, "xdg@example.invalid");

    // 5. High #10: Manual uncommitted edit in `tasks/` worktree refuses clobbering that task!
    let tasks_wt = repo_dir.join("tasks");
    let t3_file = tasks_wt.join("FIX-3 TOCTOU branch.md");
    fs::write(
        &t3_file,
        "# FIX-3: TOCTOU branch\n\nStatus: open\n\n## Description\n\nManual edit\n",
    )
    .unwrap();
    let (code, _, err) = invoke_cli(&repo_dir, &["comment", "3", "--body", "auto"], false);
    assert_eq!(
        code, 1,
        "expected refusal on dirty task file in tasks/ worktree"
    );
    assert!(err.contains("uncommitted changes"), "got: {err}");

    // 6. Pi session preparation places sessions under `$HOME/.pi/agent/sessions/dev.wincent.tasks`
    //    with a valid v3 header (`cwd` = canonical worktree) and reuses it on resume!
    let sess_home = tmp.path().join("pi-home");
    fs::create_dir_all(&sess_home).unwrap();
    let state_dir = tmp.path().join("state");
    let rec1 = tasks::cli::workflow::prepare_pi_session(
        &state_dir,
        &repo_dir,
        &wt3,
        "refs/heads/task/fix-3",
        3,
        Some(&sess_home),
    )
    .unwrap();
    assert!(
        rec1.session_file.contains("sessions/dev.wincent.tasks/"),
        "expected Pi session dir, got: {}",
        rec1.session_file
    );
    let header_line = fs::read_to_string(&rec1.session_file).unwrap();
    tasks::tail::validate_header(header_line.as_bytes(), &wt3, rec1.session_id.as_deref()).unwrap();
    let rec2 = tasks::cli::workflow::prepare_pi_session(
        &state_dir,
        &repo_dir,
        &wt3,
        "refs/heads/task/fix-3",
        3,
        Some(&sess_home),
    )
    .unwrap();
    assert_eq!(rec1.session_file, rec2.session_file);
    assert_eq!(rec1.session_id, rec2.session_id);
}

#[test]
fn publish_merge_emits_missing_ssh_revocation_file_warning_to_stderr() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(&opened, &env, "SIG", None, &test_sig_env(), true).unwrap();
    drop(opened);

    let (code, _, err) = invoke_cli(
        &repo_dir,
        &["create", "Signed task", "--body", "Details"],
        false,
    );
    assert_eq!(code, 0, "{err}");

    run_git(&repo_dir, &["branch", "task/sig-1", "main"]);
    let wt_dir = tmp.path().join("wt-sig-1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_dir.to_str().unwrap(), "task/sig-1"],
    );
    fs::write(wt_dir.join("signed.txt"), "signed work\n").unwrap();
    run_git(&wt_dir, &["add", "signed.txt"]);
    run_git(&wt_dir, &["commit", "-m", "unsigned placeholder"]);

    // Replace tip of task/sig-1 with a commit carrying SSH signature armor.
    let signed_tip = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let cur_id = tasks::inspect::reference_exact(&opened, "refs/heads/task/sig-1")
            .unwrap()
            .id
            .unwrap();
        let commit = opened.repo.find_commit(cur_id).unwrap();
        let tree_id = commit.tree_id().unwrap().detach();
        let parent_id = commit.parent_ids().next().unwrap().detach();
        let actor = tasks::worktrees::ActorSignature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            unix_seconds: 1_717_245_000,
            offset_minutes: 0,
        };
        let payload = tasks::transactions::commit_buffer(
            &opened,
            tree_id,
            &[parent_id],
            &actor,
            &actor,
            "signed task commit\n",
        )
        .unwrap();
        let sig = b"-----BEGIN SSH SIGNATURE-----\n\nQUJDRA==\n-----END SSH SIGNATURE-----\n";
        tasks::transactions::write_signed_commit(&opened, &payload, sig).unwrap()
    };
    run_git(&wt_dir, &["reset", "--hard", &signed_tip.to_string()]);

    let allowed = tmp.path().join("allowed_signers");
    fs::write(&allowed, "alice@example.invalid ssh-ed25519 AAAA\n").unwrap();
    let fake_ssh = tmp.path().join("fake-ssh-verify.sh");
    fs::write(
        &fake_ssh,
        r#"#!/bin/sh
if [ "$2" = "find-principals" ]; then
    echo 'alice@example.invalid'
    exit 0
fi
cat >/dev/null
echo 'Good "git" signature for alice@example.invalid with ED25519 key SHA256:abc'
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();

    let missing_revocation = tmp.path().join("missing_revocations");
    run_git(&repo_dir, &["config", "merge.verifySignatures", "true"]);
    run_git(&repo_dir, &["config", "gpg.format", "ssh"]);
    run_git(
        &repo_dir,
        &["config", "gpg.ssh.program", fake_ssh.to_str().unwrap()],
    );
    run_git(
        &repo_dir,
        &[
            "config",
            "gpg.ssh.allowedSignersFile",
            allowed.to_str().unwrap(),
        ],
    );
    run_git(
        &repo_dir,
        &[
            "config",
            "gpg.ssh.revocationFile",
            missing_revocation.to_str().unwrap(),
        ],
    );

    let (code, _, err) = invoke_cli(&repo_dir, &["merge", "1"], false);
    assert_eq!(code, 0, "merge failed: {err}");
    assert!(
        err.contains("warning: ssh signing revocation file configured but not found:"),
        "expected missing SSH revocation file warning on stderr, got: {err:?}"
    );
    assert!(
        err.contains("missing_revocations"),
        "expected configured revocation path in stderr warning, got: {err:?}"
    );
}
