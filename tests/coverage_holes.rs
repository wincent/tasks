use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use tasks::cli::workflow::{
    apply_cleanup, find_cleanup_candidates, resolve_hooks_dir, run_hook_if_present,
    watch_status_loop,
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
        git_config_global: None,
        git_config_system: None,
        git_config_nosystem: true,
        git_config_parameters: None,
        git_config_count: None,
        git_config_entries: Vec::new(),
        git_ceiling_directories: None,
        git_discovery_across_filesystem: None,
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
        stdout_is_tty: tty,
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
    run_hook_if_present(&opened2, &env, "post-merge", &["0"]).unwrap();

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

    let (code, _, err) = invoke_cli(&repo_dir, &["init", "--prefix", "TST"], false);
    assert_eq!(code, 0, "{err}");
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

    // 3. `status --watch` bounded loop renders ANSI clear + elapsed time!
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
    assert!(w_str.contains("\x1b[H\x1b[2J") && w_str.contains("tasks status (watching"));

    // Rejects `--json --watch` and non-TTY `--watch`!
    let (code, _, err) = invoke_cli(&repo_dir, &["status", "--json", "--watch"], true);
    assert_eq!(code, 1);
    assert!(err.contains("cannot combine"));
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
    let cands = find_cleanup_candidates(&opened, &env, &store, Some(2)).unwrap();
    assert_eq!(cands.len(), 1);
    let mut out_buf = Vec::new();
    let err =
        apply_cleanup(&wt2, &opened, &env, &cands, &test_sig_env(), &mut out_buf).unwrap_err();
    assert!(err.contains("while running from inside it"), "got: {err}");

    // Running cleanup preview prints `--apply` hint to stderr!
    let (code, out, err) = invoke_cli(&repo_dir, &["cleanup", "2"], false);
    assert_eq!(code, 0);
    assert!(out.contains("refs/heads/task/tst-2"));
    assert!(
        err.contains("--apply"),
        "expected --apply hint on stderr, got: {err}"
    );
}
