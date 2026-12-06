use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use tasks::cli::workflow::{
    TaskSessionRecord, build_status_report, merge_task, prepare_pi_session,
};
use tasks::discovery::{ConfigRecord, ConfigScope, DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::inspect::reference_exact;
use tasks::safe_fs::{create_private_temp_dir, write_private_new_file};
use tasks::signing::{parse_signing_policy, sign_payload, verify_merge_signature};
use tasks::state::repo_state_dir;
use tasks::store::TaskStore;
use tasks::transactions::{SignatureEnv, commit_buffer, write_signed_commit};
use tasks::worktrees::ActorSignature;
use tempfile::TempDir;

const TASKS_BIN: &str = env!("CARGO_BIN_EXE_tasks");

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
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn clean_env(home: &Path) -> DiscoveryEnv {
    DiscoveryEnv {
        home: Some(home.to_path_buf()),
        git_config_nosystem: true,
        git_config_global: None,
        ..Default::default()
    }
}

fn test_sig_env() -> SignatureEnv {
    SignatureEnv {
        author_name: Some("Tester".into()),
        author_email: Some("tester@example.invalid".into()),
        committer_name: Some("Tester".into()),
        committer_email: Some("tester@example.invalid".into()),
        ..Default::default()
    }
}

fn init_tasks_repo(tmp: &TempDir) -> std::path::PathBuf {
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("base.txt"), "base\n").unwrap();
    run_git(&repo_dir, &["add", "base.txt"]);
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let _ = TaskStore::init(&opened, &env, "T", Some("main"), &test_sig_env(), true).unwrap();
    repo_dir
}

fn create_task_record(
    repo_dir: &Path,
    env: &DiscoveryEnv,
    prefix: &str,
    number: usize,
    title: &str,
    topic: Option<&str>,
) {
    let opened = open_fail_closed(repo_dir, env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, env).unwrap();
    let id = format!("{prefix}-{number}");
    let topic_line = match topic {
        Some(t) => format!("Topic: {t}\n"),
        None => String::new(),
    };
    let content =
        format!("# {id}: {title}\n\nStatus: active\n{topic_line}\n## Description\n\nBody.\n");
    let filename = format!("{id} {title}.md");
    store
        .commit_changes(
            &[(&filename, content.as_bytes())],
            &[],
            &format!("create {id}"),
            &test_sig_env(),
        )
        .unwrap();
}

#[test]
fn ssh_verify_time_uses_utc_z_and_revocation_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let args_log = tmp.path().join("ssh-args.log");
    let mode_log = tmp.path().join("sig-modes.log");
    let fake_ssh = tmp.path().join("fake-ssh-keygen.sh");
    fs::write(
        &fake_ssh,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{args_log}"
sig=""
prev=""
for a in "$@"; do
    if [ "$prev" = "-s" ]; then
        sig="$a"
    fi
    prev="$a"
done
if [ -n "$sig" ]; then
    dir=$(dirname "$sig")
    if stat -f '%Lp' "$dir" >/dev/null 2>&1; then
        printf 'dir=%s file=%s\n' "$(stat -f '%Lp' "$dir")" "$(stat -f '%Lp' "$sig")" >> "{mode_log}"
    else
        printf 'dir=%s file=%s\n' "$(stat -c '%a' "$dir")" "$(stat -c '%a' "$sig")" >> "{mode_log}"
    fi
fi
if [ "$2" = "find-principals" ]; then
    echo 'alice@example.invalid'
    exit 0
fi
cat >/dev/null
echo 'Good "git" signature for alice@example.invalid with ED25519 key SHA256:abc'
"#,
            args_log = args_log.display(),
            mode_log = mode_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();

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
    if unsafe { libc::geteuid() } != 0 {
        let locked_dir = tmp.path().join("locked-rev-dir");
        fs::create_dir(&locked_dir).unwrap();
        let locked_rev = locked_dir.join("revocations");
        fs::write(&locked_rev, "").unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let res = verify_merge_signature(
            &build_policy(Some(&locked_rev)),
            payload,
            ssh_sig,
            tmp.path(),
            None,
        );
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let err = res.unwrap_err();
        assert!(
            err.contains("stat ssh signing revocation file"),
            "expected fail-closed stat error on EACCES, got: {err}"
        );
    }
}

#[test]
fn real_ssh_keygen_verify_time_respects_utc_across_timezones() {
    if Command::new("ssh-keygen").arg("-V").output().is_err() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let key_path = tmp.path().join("id_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-f"])
        .arg(&key_path)
        .arg("-q")
        .output()
        .expect("run ssh-keygen");
    assert!(keygen.status.success());
    let pub_key = fs::read_to_string(tmp.path().join("id_ed25519.pub")).unwrap();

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
    let payload_file = tmp.path().join("payload");
    fs::write(&payload_file, payload).unwrap();
    let sign = Command::new("ssh-keygen")
        .args(["-Y", "sign", "-n", "git", "-f"])
        .arg(&key_path)
        .arg(&payload_file)
        .output()
        .expect("sign payload");
    assert!(sign.status.success());
    let sig = fs::read(tmp.path().join("payload.sig")).unwrap();

    for tz in ["America/Los_Angeles", "Asia/Tokyo"] {
        let wrapper = tmp
            .path()
            .join(format!("ssh-tz-{}.sh", tz.replace('/', "_")));
        fs::write(
            &wrapper,
            format!("#!/bin/sh\nexport TZ={tz}\nexec ssh-keygen \"$@\"\n"),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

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
    fs::write(
        &key_cmd,
        format!(
            "#!/bin/sh\nprintf '%s' \"$1\" > \"{}\"\nprintf 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey\\n'\n",
            arg_capture.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&key_cmd, fs::Permissions::from_mode(0o755)).unwrap();

    let mode_log = tmp.path().join("sign-modes.log");
    let fake_ssh = tmp.path().join("fake-ssh-sign.sh");
    fs::write(
        &fake_ssh,
        format!(
            r#"#!/bin/sh
key=""
prev=""
payload=""
for a in "$@"; do
    if [ "$prev" = "-f" ]; then
        key="$a"
    fi
    prev="$a"
    payload="$a"
done
dir=$(dirname "$payload")
if stat -f '%Lp' "$dir" >/dev/null 2>&1; then
    printf 'dir=%s key=%s payload=%s\n' "$(stat -f '%Lp' "$dir")" "$(stat -f '%Lp' "$key")" "$(stat -f '%Lp' "$payload")" > "{mode_log}"
else
    printf 'dir=%s key=%s payload=%s\n' "$(stat -c '%a' "$dir")" "$(stat -c '%a' "$key")" "$(stat -c '%a' "$payload")" > "{mode_log}"
fi
printf -- '-----BEGIN SSH SIGNATURE-----\n\nQUJDRA==\n-----END SSH SIGNATURE-----\n' > "${{payload}}.sig"
"#,
            mode_log = mode_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();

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
fn private_temp_helpers_enforce_modes_and_o_excl() {
    let tmp = TempDir::new().unwrap();
    let dir1 = create_private_temp_dir(tmp.path(), "priv-").unwrap();
    let dir2 = create_private_temp_dir(tmp.path(), "priv-").unwrap();
    assert_ne!(dir1, dir2);
    assert_eq!(
        fs::symlink_metadata(&dir1).unwrap().permissions().mode() & 0o777,
        0o700
    );

    let f = dir1.join("secret.md");
    write_private_new_file(&f, b"hello").unwrap();
    assert_eq!(
        fs::symlink_metadata(&f).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // O_EXCL refuses overwriting an existing file.
    let err = write_private_new_file(&f, b"overwrite").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&f).unwrap(), b"hello");
}

#[test]
fn edit_in_editor_creates_0700_dir_and_0600_draft_and_cleans_up() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp);
    let record_file = tmp.path().join("editor-record.txt");
    let fake_editor = tmp.path().join("fake-editor.sh");
    fs::write(
        &fake_editor,
        format!(
            r#"#!/bin/sh
draft="$1"
dir=$(dirname "$draft")
if stat -f '%Lp' "$dir" >/dev/null 2>&1; then
    printf 'dir=%s file=%s path=%s\n' "$(stat -f '%Lp' "$dir")" "$(stat -f '%Lp' "$draft")" "$draft" > "{rec}"
else
    printf 'dir=%s file=%s path=%s\n' "$(stat -c '%a' "$dir")" "$(stat -c '%a' "$draft")" "$draft" > "{rec}"
fi
printf 'Edited body from test\n' > "$draft"
"#,
            rec = record_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_editor, fs::Permissions::from_mode(0o755)).unwrap();

    // Open a PTY so `tasks create` runs interactive `edit_in_editor`.
    let mut master_fd: libc::c_int = -1;
    let mut slave_fd: libc::c_int = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master_fd,
            &mut slave_fd,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty failed");
    let mut master = unsafe { fs::File::from_raw_fd(master_fd) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
    let slave_in = slave.try_clone().unwrap();
    let slave_out = slave.try_clone().unwrap();

    let mut child = Command::new(TASKS_BIN)
        .current_dir(&repo_dir)
        .env("HOME", tmp.path())
        .env("VISUAL", fake_editor.as_os_str())
        .env_remove("EDITOR")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
        .args(["create", "Editor permissions check"])
        .stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave))
        .spawn()
        .expect("spawn tasks create");

    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = master.read_to_end(&mut buf);
        buf
    });
    let status = child.wait().expect("wait tasks create");
    let output = reader.join().unwrap();
    assert!(
        status.success(),
        "tasks create failed: {}",
        String::from_utf8_lossy(&output)
    );

    let recorded = fs::read_to_string(&record_file).unwrap();
    let trimmed = recorded.trim();
    assert!(
        trimmed.starts_with("dir=700 file=600 path="),
        "expected 0o700 dir and 0o600 draft, got: {trimmed}"
    );
    let draft_path = Path::new(trimmed.strip_prefix("dir=700 file=600 path=").unwrap());
    assert!(!draft_path.exists(), "draft file should be cleaned up");
    assert!(
        !draft_path.parent().unwrap().exists(),
        "private draft tempdir should be cleaned up"
    );
}

#[test]
fn merge_task_syncs_linked_and_primary_destination_worktrees_and_preflights_before_publish() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp);
    let env = clean_env(tmp.path());

    // 1. Linked destination worktree (`topic/feat`) synced when merging from primary (`main`).
    run_git(&repo_dir, &["branch", "topic/feat", "main"]);
    let wt_topic = tmp.path().join("wt-topic");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_topic.to_str().unwrap(), "topic/feat"],
    );

    create_task_record(&repo_dir, &env, "T", 1, "Feature work", Some("topic/feat"));
    run_git(&repo_dir, &["branch", "task/t-1", "topic/feat"]);
    let wt_t1 = tmp.path().join("wt-t1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t1.to_str().unwrap(), "task/t-1"],
    );
    fs::write(wt_t1.join("feat.txt"), "feature content\n").unwrap();
    run_git(&wt_t1, &["add", "feat.txt"]);
    run_git(&wt_t1, &["commit", "-m", "add feat"]);

    // 1a. Dirty linked destination worktree MUST refuse BEFORE publishing `refs/heads/topic/feat`!
    fs::write(wt_topic.join("base.txt"), "dirty local edit\n").unwrap();
    let before_tip = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        reference_exact(&opened, "refs/heads/topic/feat")
            .unwrap()
            .id
            .unwrap()
    };
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        let err = merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap_err();
        assert!(err.contains("dirty"), "expected dirty error, got: {err}");
    }
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let after_tip = reference_exact(&opened, "refs/heads/topic/feat")
            .unwrap()
            .id
            .unwrap();
        assert_eq!(
            after_tip, before_tip,
            "dest_ref must not advance on dirty preflight failure"
        );
    }

    // Restore clean `wt_topic`, now test colliding IGNORED file caught by checkout preflight BEFORE publish!
    fs::write(wt_topic.join("base.txt"), "base\n").unwrap();
    fs::write(wt_topic.join(".gitignore"), "ignored.out\n").unwrap();
    run_git(&wt_topic, &["add", ".gitignore"]);
    run_git(&wt_topic, &["commit", "-m", "ignore ignored.out"]);
    fs::write(wt_topic.join("ignored.out"), "precious ignored file\n").unwrap();

    fs::write(wt_t1.join("ignored.out"), "incoming ignored file\n").unwrap();
    run_git(&wt_t1, &["add", "-f", "ignored.out"]);
    run_git(&wt_t1, &["commit", "-m", "force add ignored.out"]);

    let before_tip_ignored = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        reference_exact(&opened, "refs/heads/topic/feat")
            .unwrap()
            .id
            .unwrap()
    };
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        let err = merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap_err();
        assert!(
            err.contains("checkout merged destination"),
            "expected checkout preflight failure on colliding ignored file, got: {err}"
        );
    }
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let after_tip = reference_exact(&opened, "refs/heads/topic/feat")
            .unwrap()
            .id
            .unwrap();
        assert_eq!(
            after_tip, before_tip_ignored,
            "dest_ref must NOT be published when destination checkout fails"
        );
        assert_eq!(
            fs::read_to_string(wt_topic.join("ignored.out")).unwrap(),
            "precious ignored file\n"
        );
    }

    // Remove the colliding ignored file; now merge from primary MUST succeed and sync `wt_topic`!
    fs::remove_file(wt_topic.join("ignored.out")).unwrap();
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }
    assert_eq!(
        fs::read_to_string(wt_topic.join("feat.txt")).unwrap(),
        "feature content\n"
    );
    assert_eq!(
        fs::read_to_string(wt_topic.join("ignored.out")).unwrap(),
        "incoming ignored file\n"
    );
    assert!(
        run_git(&wt_topic, &["status", "--porcelain"])
            .trim()
            .is_empty(),
        "linked destination worktree should be clean after sync"
    );
    assert!(
        !repo_dir.join("feat.txt").exists(),
        "caller primary checkout on main must not receive topic/feat files"
    );

    // 2. Primary worktree (`main`) synced when caller invokes `merge_task` from a linked task worktree!
    create_task_record(&repo_dir, &env, "T", 2, "Main work from linked wt", None);
    run_git(&repo_dir, &["branch", "task/t-2", "main"]);
    let wt_t2 = tmp.path().join("wt-t2");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t2.to_str().unwrap(), "task/t-2"],
    );
    fs::write(wt_t2.join("from-linked.txt"), "hello main\n").unwrap();
    run_git(&wt_t2, &["add", "from-linked.txt"]);
    run_git(&wt_t2, &["commit", "-m", "work from linked"]);

    {
        // Open from `wt_t2` (the linked task worktree), NOT primary `repo_dir`!
        let opened_from_linked = open_fail_closed(&wt_t2, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened_from_linked, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened_from_linked,
            &env,
            &mut store,
            2,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }
    assert_eq!(
        fs::read_to_string(repo_dir.join("from-linked.txt")).unwrap(),
        "hello main\n"
    );
    assert!(
        run_git(&repo_dir, &["status", "--porcelain"])
            .trim()
            .is_empty(),
        "primary destination worktree should be clean after cross-worktree merge"
    );
}

#[test]
fn merge_task_unchecked_out_dest_passes_common_dir_to_verifier_and_signer() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp);
    let env = clean_env(tmp.path());

    // Create an UNCHECKED-OUT destination branch `topic/unchecked`.
    run_git(&repo_dir, &["branch", "topic/unchecked", "main"]);
    create_task_record(
        &repo_dir,
        &env,
        "T",
        1,
        "Signed unchecked merge",
        Some("topic/unchecked"),
    );

    // Create a signed commit on `task/t-1` using `write_signed_commit`.
    run_git(&repo_dir, &["branch", "task/t-1", "topic/unchecked"]);
    let wt_t1 = tmp.path().join("wt-t1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t1.to_str().unwrap(), "task/t-1"],
    );
    fs::write(wt_t1.join("signed.txt"), "signed\n").unwrap();
    run_git(&wt_t1, &["add", "signed.txt"]);
    run_git(&wt_t1, &["commit", "-m", "unsigned first"]);
    // Replace tip of task/t-1 with a signed commit having valid SSH signature armor.
    let signed_tip = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let cur_id = reference_exact(&opened, "refs/heads/task/t-1")
            .unwrap()
            .id
            .unwrap();
        let commit = opened.repo.find_commit(cur_id).unwrap();
        let tree_id = commit.tree_id().unwrap().detach();
        let parent_id = commit.parent_ids().next().unwrap().detach();
        let actor = ActorSignature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            unix_seconds: 1_717_245_000,
            offset_minutes: 0,
        };
        let payload = commit_buffer(
            &opened,
            tree_id,
            &[parent_id],
            &actor,
            &actor,
            "signed task\n",
        )
        .unwrap();
        let sig = b"-----BEGIN SSH SIGNATURE-----\n\nQUJDRA==\n-----END SSH SIGNATURE-----\n";
        write_signed_commit(&opened, &payload, sig).unwrap()
    };
    run_git(&wt_t1, &["reset", "--hard", &signed_tip.to_string()]);

    // Place relative `allowed_signers` ONLY inside `.git` (`common_dir`), NOT in `repo_dir` (`work_dir`)!
    let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();
    fs::write(
        common_dir.join("allowed_signers"),
        "alice@example.invalid ssh-ed25519 AAAA\n",
    )
    .unwrap();

    let pwd_log = tmp.path().join("verifier-pwd.log");
    let fake_ssh = tmp.path().join("fake-ssh-verify.sh");
    fs::write(
        &fake_ssh,
        format!(
            r#"#!/bin/sh
pwd -P >> "{pwd_log}"
if [ ! -f "allowed_signers" ]; then
    echo "missing relative allowed_signers in $(pwd -P)" >&2
    exit 1
fi
if [ "$2" = "find-principals" ]; then
    echo 'alice@example.invalid'
    exit 0
fi
cat >/dev/null
echo 'Good "git" signature for alice@example.invalid with ED25519 key SHA256:abc'
"#,
            pwd_log = pwd_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();

    run_git(&repo_dir, &["config", "merge.verifySignatures", "true"]);
    run_git(&repo_dir, &["config", "gpg.format", "ssh"]);
    run_git(
        &repo_dir,
        &["config", "gpg.ssh.program", fake_ssh.to_str().unwrap()],
    );
    // Relative path: MUST resolve against `opened.common_dir` when `topic/unchecked` is unchecked out!
    run_git(
        &repo_dir,
        &["config", "gpg.ssh.allowedSignersFile", "allowed_signers"],
    );

    // Run `merge_task` from primary worktree (`repo_dir`, checked out to `main`).
    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }

    let pwds = fs::read_to_string(&pwd_log).unwrap();
    let expected_dir = common_dir.to_string_lossy();
    assert!(!pwds.trim().is_empty());
    for line in pwds.lines() {
        assert_eq!(
            line, expected_dir,
            "unchecked-out verifier must run in common_dir ({expected_dir}), not caller work_dir"
        );
    }

    // Also verify `sign_payload` runs in `common_dir` for a diverged 3-way merge
    // into an unchecked-out destination!
    let topic_tip_before = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        reference_exact(&opened, "refs/heads/topic/unchecked")
            .unwrap()
            .id
            .unwrap()
    };
    let signer_pwd_log = tmp.path().join("signer-pwd.log");
    let fake_gpg_sign = tmp.path().join("fake-gpg-sign.sh");
    fs::write(
        &fake_gpg_sign,
        format!(
            r#"#!/bin/sh
pwd -P >> "{pwd_log}"
cat >/dev/null
printf '[GNUPG:] SIG_CREATED D 1 8 00 1717245000 AAAA\n' >&2
printf -- '-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n-----END PGP SIGNATURE-----\n'
"#,
            pwd_log = signer_pwd_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_gpg_sign, fs::Permissions::from_mode(0o755)).unwrap();
    let topic_cfg = tmp.path().join("topic-signing.gitconfig");
    fs::write(
        &topic_cfg,
        format!(
            "[commit]\n\tgpgsign = true\n[gpg]\n\tformat = openpgp\n\tprogram = {}\n",
            fake_gpg_sign.display()
        ),
    )
    .unwrap();
    run_git(&repo_dir, &["config", "--unset", "merge.verifySignatures"]);
    run_git(
        &repo_dir,
        &[
            "config",
            "includeIf.onbranch:topic/unchecked.path",
            topic_cfg.to_str().unwrap(),
        ],
    );

    // Create task 2 from `main` (which is behind `topic/unchecked`, forcing a 3-way merge!).
    create_task_record(
        &repo_dir,
        &env,
        "T",
        2,
        "Diverged signed unchecked merge",
        Some("topic/unchecked"),
    );
    run_git(&repo_dir, &["branch", "task/t-2", "main"]);
    let wt_t2 = tmp.path().join("wt-t2");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t2.to_str().unwrap(), "task/t-2"],
    );
    fs::write(wt_t2.join("side2.txt"), "side2\n").unwrap();
    run_git(&wt_t2, &["add", "side2.txt"]);
    run_git(&wt_t2, &["commit", "-m", "side2"]);

    {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened,
            &env,
            &mut store,
            2,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }
    let signer_pwds = fs::read_to_string(&signer_pwd_log).unwrap();
    assert!(!signer_pwds.trim().is_empty());
    for line in signer_pwds.lines() {
        assert_eq!(
            line, expected_dir,
            "unchecked-out signer must run in common_dir ({expected_dir}), not caller work_dir"
        );
    }
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let topic_tip_after = reference_exact(&opened, "refs/heads/topic/unchecked")
        .unwrap()
        .id
        .unwrap();
    assert_ne!(topic_tip_after, topic_tip_before);
}

#[test]
fn merge_task_bare_in_dot_git_layout_syncs_linked_dest_worktree() {
    let tmp = TempDir::new().unwrap();
    let container = tmp.path().join("container");
    let bare_git = container.join(".git");
    fs::create_dir_all(&bare_git).unwrap();
    run_git(&bare_git, &["init", "--bare", "-b", "main"]);

    // Seed an initial commit via a linked `main` worktree.
    let main_wt = container.join("main");
    run_git(
        &bare_git,
        &[
            "worktree",
            "add",
            "--orphan",
            "-b",
            "main",
            main_wt.to_str().unwrap(),
        ],
    );
    fs::write(main_wt.join("README.md"), "hello\n").unwrap();
    run_git(&main_wt, &["add", "README.md"]);
    run_git(&main_wt, &["commit", "-m", "initial"]);

    let env = clean_env(tmp.path());
    {
        let opened = open_fail_closed(&main_wt, &env, &OpenHooks::default()).unwrap();
        let _ = TaskStore::init(&opened, &env, "B", Some("main"), &test_sig_env(), true).unwrap();
    }
    create_task_record(&main_wt, &env, "B", 1, "Bare layout merge", None);
    run_git(&main_wt, &["branch", "task/b-1", "main"]);
    let wt_b1 = container.join("wt-b1");
    run_git(
        &main_wt,
        &["worktree", "add", wt_b1.to_str().unwrap(), "task/b-1"],
    );
    fs::write(wt_b1.join("bare-sync.txt"), "synced\n").unwrap();
    run_git(&wt_b1, &["add", "bare-sync.txt"]);
    run_git(&wt_b1, &["commit", "-m", "add bare-sync"]);

    // Merge from `wt_b1` (NOT `main_wt`) in bare-in-.git layout.
    {
        let opened = open_fail_closed(&wt_b1, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::open(&opened, &env).unwrap();
        let mut out = Vec::new();
        merge_task(
            &opened,
            &env,
            &mut store,
            1,
            None,
            &test_sig_env(),
            &mut out,
        )
        .unwrap();
    }
    assert_eq!(
        fs::read_to_string(main_wt.join("bare-sync.txt")).unwrap(),
        "synced\n"
    );
    assert!(
        run_git(&main_wt, &["status", "--porcelain"])
            .trim()
            .is_empty()
    );
}

#[test]
fn build_status_report_rejects_symlink_fifo_and_invalid_session_headers() {
    use std::os::unix::ffi::OsStrExt;

    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp);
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
        };
        let bytes = serde_json::to_vec(&claim).unwrap();
        fs::write(state_dir.join("claim-1.json"), bytes).unwrap();
    };

    // 1. Positive control: valid regular session file with matching header reports activity.
    let report = build_status_report(&opened, &env, &store).unwrap();
    assert_eq!(report.tasks.len(), 1);
    assert_eq!(report.tasks[0].activity.as_deref(), Some("running bash"));

    // 2. Symlinked session file is rejected (O_NOFOLLOW).
    let link_session = tmp.path().join("link-session.jsonl");
    symlink(&valid_session, &link_session).unwrap();
    write_claim(&link_session, Some(&session_id));
    let report = build_status_report(&opened, &env, &store).unwrap();
    assert_eq!(
        report.tasks[0].activity, None,
        "symlinked session file must not be followed"
    );

    // 3. FIFO session file is rejected immediately without blocking (O_NONBLOCK + fstat).
    let fifo_session = tmp.path().join("fifo-session.jsonl");
    let mut c_fifo = fifo_session.as_os_str().as_bytes().to_vec();
    c_fifo.push(0);
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr().cast(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed");
    write_claim(&fifo_session, Some(&session_id));
    let report = build_status_report(&opened, &env, &store).unwrap();
    assert_eq!(
        report.tasks[0].activity, None,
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
    let report = build_status_report(&opened, &env, &store).unwrap();
    assert_eq!(
        report.tasks[0].activity, None,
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
    let report = build_status_report(&opened, &env, &store).unwrap();
    assert_eq!(
        report.tasks[0].activity, None,
        "session with mismatched session_id must be rejected"
    );

    // 6. Regular file without a valid session header is rejected before polling.
    let no_header_session = tmp.path().join("no-header.jsonl");
    fs::write(&no_header_session, activity_line).unwrap();
    write_claim(&no_header_session, Some(&session_id));
    let report = build_status_report(&opened, &env, &store).unwrap();
    assert_eq!(
        report.tasks[0].activity, None,
        "session file missing valid header must be rejected"
    );
}
