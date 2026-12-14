use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use crate::fixtures::{
    FakeOpenPgpSignerOpts, FakeSshSignerOpts, FakeSshVerifierOpts, PermissionsGuard, clean_env,
    generate_ssh_ed25519_keypair, invoke_cli, run_git, skip_if_root, ssh_sign_git_payload,
    test_sig_env, write_executable, write_fake_openpgp_signer, write_fake_ssh_signer,
    write_fake_ssh_verifier,
};
use tasks::discovery::{ConfigRecord, ConfigScope, DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::signing::{parse_signing_policy, sign_payload, verify_merge_signature};
use tasks::store::TaskStore;
use tasks::worktrees::ActorSignature;
use tempfile::TempDir;

#[test]
fn ssh_verify_time_uses_utc_z_and_revocation_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let args_log = tmp.path().join("ssh-args.log");
    let mode_log = tmp.path().join("sig-modes.log");
    let fake_ssh = tmp.path().join("fake-ssh-keygen.sh");
    write_fake_ssh_verifier(
        &fake_ssh,
        FakeSshVerifierOpts {
            args_log: Some(&args_log),
            mode_log: Some(&mode_log),
            ..FakeSshVerifierOpts::default()
        },
    );

    let allowed = tmp.path().join("allowed_signers");
    fs::write(&allowed, "alice@example.invalid ssh-ed25519 AAAA\n").unwrap();
    let ssh_sig = b"-----BEGIN SSH SIGNATURE-----\n\nQUJDRA==\n-----END SSH SIGNATURE-----\n";
    // 1717245000 == 2024-06-01T12:30:00Z
    let payload = b"tree 0000000000000000000000000000000000000000\ncommitter Alice <alice@example.invalid> 1717245000 -0700\n\nmsg\n";

    let build_policy = |rev: Option<&Path>| {
        let mut records = vec![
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
        ];
        if let Some(r) = rev {
            records.push(ConfigRecord {
                key: "gpg.ssh.revocationfile".into(),
                value: Some(r.to_string_lossy().into_owned()),
                origin: None,
                scope: ConfigScope::Local,
            });
        }
        parse_signing_policy(&records, Some(tmp.path())).unwrap()
    };

    // 1. Verify-time passes trailing Z and temp signature dir/file are 0o700 / 0o600.
    let policy_ok = build_policy(None);
    verify_merge_signature(&policy_ok, payload, ssh_sig, tmp.path(), None).unwrap();
    let logged_args = fs::read_to_string(&args_log).unwrap();
    let lines: Vec<&str> = logged_args.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "expected find-principals + verify: {logged_args}"
    );
    assert!(
        lines[0].contains("-Overify-time=20240601123000Z"),
        "find-principals missing UTC Z verify-time: {}",
        lines[0]
    );
    assert!(
        lines[1].contains("-Overify-time=20240601123000Z"),
        "verify missing UTC Z verify-time: {}",
        lines[1]
    );
    let logged_modes = fs::read_to_string(&mode_log).unwrap();
    for line in logged_modes.lines() {
        assert_eq!(
            line, "dir=700 file=600",
            "insecure signature temp permissions: {logged_modes}"
        );
    }

    // 2. Missing revocation file (ENOENT) still warns and succeeds.
    let missing_rev = tmp.path().join("does-not-exist");
    let mut diag = Vec::new();
    verify_merge_signature(
        &build_policy(Some(&missing_rev)),
        payload,
        ssh_sig,
        tmp.path(),
        Some(&mut diag),
    )
    .unwrap();
    assert!(String::from_utf8_lossy(&diag).contains("not found"));

    // 3. ELOOP on revocationFile MUST fail closed (not warn-and-ignore).
    let loop_a = tmp.path().join("rev-loop-a");
    let loop_b = tmp.path().join("rev-loop-b");
    symlink(&loop_b, &loop_a).unwrap();
    symlink(&loop_a, &loop_b).unwrap();
    let mut diag_loop = Vec::new();
    let err = verify_merge_signature(
        &build_policy(Some(&loop_a)),
        payload,
        ssh_sig,
        tmp.path(),
        Some(&mut diag_loop),
    )
    .unwrap_err();
    assert!(
        err.contains("stat ssh signing revocation file"),
        "expected fail-closed stat error on ELOOP, got: {err}"
    );
    assert!(
        diag_loop.is_empty(),
        "must not emit not-found warning on ELOOP"
    );

    // 4. ENOTDIR on revocationFile (traversing a regular file) MUST fail closed.
    let not_a_dir = tmp.path().join("regular-file");
    fs::write(&not_a_dir, "x").unwrap();
    let enotdir_rev = not_a_dir.join("revocations");
    let err = verify_merge_signature(
        &build_policy(Some(&enotdir_rev)),
        payload,
        ssh_sig,
        tmp.path(),
        None,
    )
    .unwrap_err();
    assert!(
        err.contains("stat ssh signing revocation file"),
        "expected fail-closed stat error on ENOTDIR, got: {err}"
    );

    // 5. EACCES on revocationFile parent directory MUST fail closed (when non-root).
    if !skip_if_root(
        "EACCES revocationFile check in ssh_verify_time_uses_utc_z_and_revocation_fails_closed",
    ) {
        let locked_dir = tmp.path().join("locked-rev-dir");
        fs::create_dir(&locked_dir).unwrap();
        let locked_rev = locked_dir.join("revocations");
        fs::write(&locked_rev, "").unwrap();
        let mut perms = PermissionsGuard::new();
        perms.set_mode(&locked_dir, 0o000, 0o700);
        let res = verify_merge_signature(
            &build_policy(Some(&locked_rev)),
            payload,
            ssh_sig,
            tmp.path(),
            None,
        );
        perms.restore_now(&locked_dir);
        let err = res.unwrap_err();
        assert!(
            err.contains("stat ssh signing revocation file"),
            "expected fail-closed stat error on EACCES, got: {err}"
        );
    }
}

#[test]
fn real_ssh_keygen_verify_time_respects_utc_across_timezones() {
    let tmp = TempDir::new().unwrap();
    let (key_path, _pub_key_path, pub_key) = generate_ssh_ed25519_keypair(tmp.path());

    // Key is valid ONLY between 2024-06-01T12:00:00Z and 2024-06-01T13:00:00Z.
    // Without the trailing 'Z', TZ=America/Los_Angeles (UTC-7) shifts 12:30 to
    // 19:30Z which is outside the validity window and fails verification!
    let allowed = tmp.path().join("allowed_signers");
    fs::write(
        &allowed,
        format!(
            "alice@example.invalid valid-after=\"20240601120000Z\",valid-before=\"20240601130000Z\" {}\n",
            pub_key.trim()
        ),
    )
    .unwrap();

    let payload = b"tree 0000000000000000000000000000000000000000\ncommitter Alice <alice@example.invalid> 1717245000 -0700\n\nmsg\n";
    let sig = ssh_sign_git_payload(&key_path, payload);

    for tz in ["America/Los_Angeles", "Asia/Tokyo"] {
        let wrapper = tmp
            .path()
            .join(format!("ssh-tz-{}.sh", tz.replace('/', "_")));
        write_executable(
            &wrapper,
            &format!("#!/bin/sh\nexport TZ={tz}\nexec ssh-keygen \"$@\"\n"),
        );

        let records = vec![
            ConfigRecord {
                key: "merge.verifysignatures".into(),
                value: Some("true".into()),
                origin: None,
                scope: ConfigScope::Local,
            },
            ConfigRecord {
                key: "gpg.ssh.program".into(),
                value: Some(wrapper.to_string_lossy().into_owned()),
                origin: None,
                scope: ConfigScope::Local,
            },
            ConfigRecord {
                key: "gpg.ssh.allowedsignersfile".into(),
                value: Some(allowed.to_string_lossy().into_owned()),
                origin: None,
                scope: ConfigScope::Local,
            },
        ];
        let policy = parse_signing_policy(&records, Some(tmp.path())).unwrap();
        verify_merge_signature(&policy, payload, &sig, tmp.path(), None)
            .unwrap_or_else(|e| panic!("real ssh-keygen verify failed under TZ={tz}: {e}"));
    }
}

#[test]
fn ssh_sign_payload_utf8_default_key_command_and_private_temp_files() {
    let tmp = TempDir::new().unwrap();
    let utf8_dir = tmp.path().join("josé-日本語");
    fs::create_dir(&utf8_dir).unwrap();
    let arg_capture = tmp.path().join("utf8-arg.txt");
    let key_cmd = utf8_dir.join("key-cmd.sh");
    write_executable(
        &key_cmd,
        &format!(
            "#!/bin/sh\nprintf '%s' \"$1\" > \"{}\"\nprintf 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey\\n'\n",
            arg_capture.display()
        ),
    );

    let mode_log = tmp.path().join("sign-modes.log");
    let fake_ssh = tmp.path().join("fake-ssh-sign.sh");
    write_fake_ssh_signer(
        &fake_ssh,
        FakeSshSignerOpts {
            mode_log: Some(&mode_log),
            ..FakeSshSignerOpts::default()
        },
    );

    let records = vec![
        ConfigRecord {
            key: "commit.gpgsign".into(),
            value: Some("true".into()),
            origin: None,
            scope: ConfigScope::Local,
        },
        ConfigRecord {
            key: "gpg.format".into(),
            value: Some("ssh".into()),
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
            key: "gpg.ssh.defaultkeycommand".into(),
            value: Some(format!("\"{}\" \"café-π\"", key_cmd.display())),
            origin: None,
            scope: ConfigScope::Local,
        },
    ];
    let policy = parse_signing_policy(&records, Some(tmp.path())).unwrap();
    let committer = ActorSignature {
        name: "Tester".into(),
        email: "tester@example.invalid".into(),
        unix_seconds: 1_717_245_000,
        offset_minutes: 0,
    };
    let sig = sign_payload(
        &policy,
        b"payload",
        &committer,
        tmp.path(),
        Some(tmp.path()),
    )
    .unwrap();
    assert!(String::from_utf8_lossy(&sig).contains("BEGIN SSH SIGNATURE"));
    assert_eq!(fs::read_to_string(&arg_capture).unwrap(), "café-π");
    assert_eq!(
        fs::read_to_string(&mode_log).unwrap().trim(),
        "dir=700 key=600 payload=600"
    );
}

#[test]
fn real_ssh_keygen_verifies_non_utf8_commit_payload() {
    let tmp = TempDir::new().unwrap();
    let (key_path, _pub_key_path, pub_key) = generate_ssh_ed25519_keypair(tmp.path());

    // Key is valid only around 2024-06-01T12:30:00Z (1717245000), ensuring
    // verification actually parsed the committer timestamp from raw bytes.
    let allowed = tmp.path().join("allowed_signers");
    fs::write(
        &allowed,
        format!(
            "alice@example.invalid valid-after=\"20240601120000Z\",valid-before=\"20240601130000Z\" {}\n",
            pub_key.trim()
        ),
    )
    .unwrap();

    let payload = b"tree 0000000000000000000000000000000000000000\n\
author Jos\xe9 <jose@example.invalid> 1717245000 -0700\n\
committer Ren\xe9 <rene@example.invalid> 1717245000 -0700\n\
encoding ISO-8859-1\n\
\n\
caf\xe9 \xff\n";
    let sig = ssh_sign_git_payload(&key_path, payload);

    let records = vec![
        ConfigRecord {
            key: "merge.verifysignatures".into(),
            value: Some("true".into()),
            origin: None,
            scope: ConfigScope::Local,
        },
        ConfigRecord {
            key: "gpg.ssh.allowedsignersfile".into(),
            value: Some(allowed.to_string_lossy().into_owned()),
            origin: None,
            scope: ConfigScope::Local,
        },
    ];
    let policy = parse_signing_policy(&records, Some(tmp.path())).unwrap();
    verify_merge_signature(&policy, payload, &sig, tmp.path(), None)
        .expect("SSH verification should succeed on non-UTF-8 commit payload");
}

struct TasksSigningFixture {
    tmp: TempDir,
    home: PathBuf,
    repo_dir: PathBuf,
    wt_other: PathBuf,
    common_dir: PathBuf,
    signers_dir: PathBuf,
    env: DiscoveryEnv,
}

impl TasksSigningFixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        run_git(&repo_dir, &["config", "user.name", "Tester"]);
        run_git(
            &repo_dir,
            &["config", "user.email", "tester@example.invalid"],
        );
        fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "initial commit"]);

        let wt_other = tmp.path().join("wt-other");
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                "feature/unrelated",
                wt_other.to_str().unwrap(),
                "main",
            ],
        );

        let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();
        let signers_dir = common_dir.join("signers");
        fs::create_dir_all(&signers_dir).unwrap();

        // Place decoy failing scripts at the same relative path in caller worktrees
        // to prove `create_tasks_commit` never resolves signers against caller `work_dir`.
        for decoy_root in [&repo_dir, &wt_other] {
            let decoy_dir = decoy_root.join("signers");
            fs::create_dir_all(&decoy_dir).unwrap();
            for name in ["fake-gpg.sh", "fake-ssh.sh", "default-key.sh"] {
                write_executable(
                    &decoy_dir.join(name),
                    "#!/bin/sh\necho 'signer must not run in caller worktree' >&2\nexit 1\n",
                );
            }
        }

        let env = clean_env(&home);
        Self {
            tmp,
            home,
            repo_dir,
            wt_other,
            common_dir,
            signers_dir,
            env,
        }
    }
}

#[test]
fn create_tasks_commit_openpgp_resolves_relative_signer_in_common_dir() {
    let fx = TasksSigningFixture::new();
    let gpg_pwd_log = fx.tmp.path().join("tasks-gpg-pwd.log");
    write_fake_openpgp_signer(
        &fx.signers_dir.join("fake-gpg.sh"),
        FakeOpenPgpSignerOpts {
            pwd_log: Some(&gpg_pwd_log),
        },
    );
    run_git(&fx.repo_dir, &["config", "commit.gpgsign", "true"]);
    run_git(&fx.repo_dir, &["config", "gpg.format", "openpgp"]);
    run_git(
        &fx.repo_dir,
        &["config", "gpg.program", "./signers/fake-gpg.sh"],
    );

    let sig_env = test_sig_env();

    // 1. Prospective `TaskStore::init` (no `tasks/` worktree yet) from primary checkout.
    {
        let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
        TaskStore::init(&opened, &fx.env, "SIG", None, &sig_env, false).unwrap();
    }
    assert!(!fx.repo_dir.join("tasks").exists());

    // 2. Prospective `create_task` + `commit_status_for_topic` from unrelated worktree.
    {
        let opened = open_fail_closed(&fx.wt_other, &fx.env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &fx.env).unwrap();
        store
            .create_task("Prospective task", None, "Body", &sig_env, false)
            .unwrap();
        store
            .commit_status_for_topic(1, "active", None, None, &sig_env)
            .unwrap();
    }
    assert!(!fx.repo_dir.join("tasks").exists());

    // 3. Checked-out `tasks/` create from unrelated worktree + comment from primary checkout.
    let (code, _, err) = invoke_cli(
        &fx.wt_other,
        &fx.home,
        &["create", "Checked-out task", "--body", "Body 2"],
    );
    assert_eq!(code, 0, "signed create from wt_other failed: {err}");
    assert!(fx.repo_dir.join("tasks").is_dir());

    let (code, _, err) = invoke_cli(
        &fx.repo_dir,
        &fx.home,
        &["comment", "2", "--body", "Signed comment"],
    );
    assert_eq!(code, 0, "signed comment from repo_dir failed: {err}");

    let expected_dir = fx.common_dir.to_string_lossy();
    let gpg_pwds: Vec<String> = fs::read_to_string(&gpg_pwd_log)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        gpg_pwds.len(),
        5,
        "expected 5 OpenPGP signer invocations, got: {gpg_pwds:?}"
    );
    for dir in &gpg_pwds {
        assert_eq!(
            dir,
            expected_dir.as_ref(),
            "tasks commit OpenPGP signer must run in common_dir ({expected_dir}), got {dir}"
        );
    }
    let pgp_tip = run_git(&fx.repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    assert!(
        pgp_tip.contains("gpgsig -----BEGIN PGP SIGNATURE-----"),
        "expected OpenPGP signature on tasks tip:\n{pgp_tip}"
    );
    run_git(&fx.repo_dir, &["fsck", "--strict"]);
}

#[test]
fn create_tasks_commit_ssh_resolves_relative_signer_and_key_in_common_dir() {
    let fx = TasksSigningFixture::new();
    let sig_env = test_sig_env();

    // Seed checked-out `tasks/` store with a task before enabling SSH signing.
    {
        let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
        TaskStore::init(&opened, &fx.env, "SIG", None, &sig_env, true).unwrap();
    }
    {
        let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &fx.env).unwrap();
        store
            .create_task("Seed task", None, "Body", &sig_env, false)
            .unwrap();
    }
    assert!(fx.repo_dir.join("tasks").is_dir());

    // Place relative `gpg.ssh.program` and relative `user.signingKey` ONLY in `common_dir`,
    // plus a decoy script in `tasks/` too.
    let ssh_pwd_log = fx.tmp.path().join("tasks-ssh-pwd.log");
    fs::write(fx.signers_dir.join("signing.key"), "COMMON_DIR_SSH_KEY\n").unwrap();
    write_fake_ssh_signer(
        &fx.signers_dir.join("fake-ssh.sh"),
        FakeSshSignerOpts {
            pwd_log: Some(&ssh_pwd_log),
            require_key_file: true,
            ..FakeSshSignerOpts::default()
        },
    );
    let tasks_decoy_dir = fx.repo_dir.join("tasks/signers");
    fs::create_dir_all(&tasks_decoy_dir).unwrap();
    write_executable(
        &tasks_decoy_dir.join("fake-ssh.sh"),
        "#!/bin/sh\necho 'signer must not run in tasks worktree' >&2\nexit 1\n",
    );

    run_git(&fx.repo_dir, &["config", "commit.gpgsign", "true"]);
    run_git(&fx.repo_dir, &["config", "gpg.format", "ssh"]);
    run_git(
        &fx.repo_dir,
        &["config", "gpg.ssh.program", "./signers/fake-ssh.sh"],
    );
    run_git(
        &fx.repo_dir,
        &["config", "user.signingKey", "signers/signing.key"],
    );

    // 1. Checked-out `tasks/` update from unrelated worktree.
    let (code, _, err) = invoke_cli(
        &fx.wt_other,
        &fx.home,
        &["comment", "1", "--body", "SSH signed comment"],
    );
    assert_eq!(code, 0, "SSH-signed comment from wt_other failed: {err}");
    let ssh_tip = run_git(&fx.repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    assert!(
        ssh_tip.contains("gpgsig -----BEGIN SSH SIGNATURE-----"),
        "expected SSH signature on checked-out tasks tip:\n{ssh_tip}"
    );

    // 2. Remove `tasks/` worktree to return to prospective mode and update from `wt_other`.
    fs::remove_dir_all(&tasks_decoy_dir).unwrap();
    run_git(&fx.repo_dir, &["worktree", "remove", "tasks"]);
    assert!(!fx.repo_dir.join("tasks").exists());
    {
        let opened = open_fail_closed(&fx.wt_other, &fx.env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &fx.env).unwrap();
        store
            .commit_status_for_topic(1, "closed", None, None, &sig_env)
            .unwrap();
    }

    let expected_dir = fx.common_dir.to_string_lossy();
    let ssh_pwds: Vec<String> = fs::read_to_string(&ssh_pwd_log)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(
        ssh_pwds.len(),
        2,
        "expected 2 SSH signer invocations, got: {ssh_pwds:?}"
    );
    for dir in &ssh_pwds {
        assert_eq!(
            dir,
            expected_dir.as_ref(),
            "tasks commit SSH signer must run in common_dir ({expected_dir}), got {dir}"
        );
    }
    let final_tip = run_git(&fx.repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    assert!(
        final_tip.contains("gpgsig -----BEGIN SSH SIGNATURE-----"),
        "expected SSH signature on prospective tasks tip:\n{final_tip}"
    );
    run_git(&fx.repo_dir, &["fsck", "--strict"]);
}

#[test]
fn create_tasks_commit_ssh_resolves_relative_default_key_command_in_common_dir() {
    let fx = TasksSigningFixture::new();
    let sig_env = test_sig_env();

    // Seed prospective `tasks` branch before enabling SSH signing.
    {
        let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
        TaskStore::init(&opened, &fx.env, "SIG", None, &sig_env, false).unwrap();
    }
    assert!(!fx.repo_dir.join("tasks").exists());

    let ssh_pwd_log = fx.tmp.path().join("tasks-ssh-pwd.log");
    write_fake_ssh_signer(
        &fx.signers_dir.join("fake-ssh.sh"),
        FakeSshSignerOpts {
            pwd_log: Some(&ssh_pwd_log),
            require_key_file: true,
            ..FakeSshSignerOpts::default()
        },
    );
    let key_cmd_pwd_log = fx.tmp.path().join("tasks-default-key-pwd.log");
    write_executable(
        &fx.signers_dir.join("default-key.sh"),
        &format!(
            r#"#!/bin/sh
set -e
pwd -P >> "{pwd_log}"
printf 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey\n'
"#,
            pwd_log = key_cmd_pwd_log.display()
        ),
    );

    run_git(&fx.repo_dir, &["config", "commit.gpgsign", "true"]);
    run_git(&fx.repo_dir, &["config", "gpg.format", "ssh"]);
    run_git(
        &fx.repo_dir,
        &["config", "gpg.ssh.program", "./signers/fake-ssh.sh"],
    );
    run_git(
        &fx.repo_dir,
        &[
            "config",
            "gpg.ssh.defaultKeyCommand",
            "./signers/default-key.sh",
        ],
    );

    {
        let opened = open_fail_closed(&fx.wt_other, &fx.env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &fx.env).unwrap();
        store
            .create_task("Default key command task", None, "Body", &sig_env, false)
            .unwrap();
    }

    let expected_dir = fx.common_dir.to_string_lossy().into_owned();
    let ssh_pwds: Vec<String> = fs::read_to_string(&ssh_pwd_log)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(ssh_pwds, vec![expected_dir.clone()]);

    let key_cmd_pwds: Vec<String> = fs::read_to_string(&key_cmd_pwd_log)
        .unwrap()
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(key_cmd_pwds, vec![expected_dir]);

    let final_tip = run_git(&fx.repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    assert!(
        final_tip.contains("gpgsig -----BEGIN SSH SIGNATURE-----"),
        "expected SSH signature on final tasks tip:\n{final_tip}"
    );
    run_git(&fx.repo_dir, &["fsck", "--strict"]);
}
