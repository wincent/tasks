use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use std::thread;

use crate::common::{PtyOptions, is_root, make_fifo, open_pty, pty_stdio_all};
use crate::fixtures::{clean_env, init_tasks_repo_with, run_git, tasks_cmd, test_sig_env};

use gix::objs::tree::{Entry as TreeEntryObj, EntryKind};
use gix::prelude::Write as ObjWrite;
use tasks::cli::workflow::{
    TaskSessionRecord, WatchStateCollector, apply_cleanup, default_task_worktree_dir,
    ensure_task_worktree, find_task_worktree, merge_task, planned_worktree_parent,
    prepare_pi_session, run_cleanup,
};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{ConfigRecord, ConfigScope, DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::inspect::{
    STATUS_INDEX_MODIFIED, STATUS_WT_MODIFIED, STATUS_WT_NEW, STATUS_WT_UNREADABLE,
    describe_changes, read_head, reference_exact, references_with_prefix, status_and_index_audit,
};
use tasks::process::run_captured;
use tasks::safe_fs::{create_private_temp_dir, write_private_new_file};
use tasks::signing::{parse_signing_policy, sign_payload, verify_merge_signature};
use tasks::sparse_merge::{SparseMergeError, merge_clean_into_index, sparse_checkout_trees};
use tasks::state::repo_state_dir;
use tasks::store::TaskStore;
use tasks::terminal::Presentation;
use tasks::transactions::{SignatureEnv, branch_signatures, commit_buffer, write_signed_commit};
use tasks::worktrees::{
    ActorSignature, add_attached_worktree, add_detached_worktree_with_committer,
};
use tempfile::TempDir;

fn init_tasks_repo(tmp: &TempDir) -> std::path::PathBuf {
    init_tasks_repo_with(tmp, "T", Some("main"), true).0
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
    if !is_root() {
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
    let (mut master, slave) = open_pty(PtyOptions::default());
    let (slave_in, slave_out, slave_err) = pty_stdio_all(slave);

    let mut child = tasks_cmd(&repo_dir, tmp.path())
        .env("VISUAL", fake_editor.as_os_str())
        .env_remove("EDITOR")
        .args(["create", "Editor permissions check"])
        .stdin(slave_in)
        .stdout(slave_out)
        .stderr(slave_err)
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
    fs::write(wt_topic.join("README.md"), "dirty local edit\n").unwrap();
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
    fs::write(wt_topic.join("README.md"), "# Demo\n").unwrap();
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
fn checkout_and_worktree_handle_submodules_guard_symlinks_and_dot_git_and_preserve_stat() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    fs::write(repo_dir.join("untouched.txt"), "keep-me\n").unwrap();
    fs::write(repo_dir.join("changed.txt"), "v1\n").unwrap();
    run_git(&repo_dir, &["add", "untouched.txt", "changed.txt"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let base_commit = opened.repo.head_commit().unwrap();
    let base_tree = base_commit.tree_id().unwrap().detach();

    // Capture the real on-disk Stat for untouched.txt before checkout/merge.
    let before_index = opened.repo.open_index().unwrap();
    let before_stat = before_index
        .entry_by_path("untouched.txt".into())
        .expect("untouched entry")
        .stat;
    assert_ne!(before_stat, gix::index::entry::Stat::default());

    // Build a target tree containing:
    // - untouched.txt (unchanged)
    // - changed.txt (updated)
    // - submod (Mode::COMMIT pointing to an OID NOT in this ODB!)
    let fake_submod_oid =
        gix::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();
    let v2_blob = opened.repo.write_blob(b"v2\n").unwrap().detach();
    let mut editor = opened.repo.edit_tree(base_tree).unwrap();
    editor
        .upsert("changed.txt", EntryKind::Blob, v2_blob)
        .unwrap();
    editor
        .upsert("libs/submod", EntryKind::Commit, fake_submod_oid)
        .unwrap();
    let submod_tree = editor.write().unwrap().detach();

    // Create a branch pointing at a commit with submod_tree.
    let submod_commit_id = opened
        .repo
        .write_object(gix::objs::Commit {
            tree: submod_tree,
            parents: vec![base_commit.id].into(),
            author: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(1700000100, 0),
            },
            committer: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(1700000100, 0),
            },
            encoding: None,
            message: "add submodule\n".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();
    run_git(
        &repo_dir,
        &[
            "update-ref",
            "refs/heads/with-submod",
            &submod_commit_id.to_string(),
        ],
    );

    // 1. add_attached_worktree materializes Mode::COMMIT as an empty dir (never calling find_blob).
    let wt_attached = tmp.path().join("wt-attached");
    add_attached_worktree(
        &opened,
        &env,
        "wt-attached",
        &wt_attached,
        "refs/heads/with-submod",
    )
    .unwrap();
    assert!(wt_attached.join("libs/submod").is_dir());
    assert!(
        fs::read_dir(wt_attached.join("libs/submod"))
            .unwrap()
            .next()
            .is_none()
    );

    // 2. add_detached_worktree_with_committer also materializes Mode::COMMIT as an empty dir.
    let wt_detached = tmp.path().join("wt-detached");
    let committer = ActorSignature {
        name: "Tester".to_string(),
        email: "tester@example.invalid".to_string(),
        unix_seconds: 1700000200,
        offset_minutes: 0,
    };
    add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-detached",
        &wt_detached,
        submod_commit_id,
        &committer,
        None,
    )
    .unwrap();
    assert!(wt_detached.join("libs/submod").is_dir());

    // 3. sparse_checkout_trees materializes Mode::COMMIT as an empty dir AND preserves
    //    untouched.txt's original Stat metadata in the index!
    sparse_checkout_trees(&opened, base_tree, submod_tree).unwrap();
    assert!(repo_dir.join("libs/submod").is_dir());
    assert_eq!(
        fs::read_to_string(repo_dir.join("changed.txt")).unwrap(),
        "v2\n"
    );
    let after_index = opened.repo.open_index().unwrap();
    let after_stat = after_index
        .entry_by_path("untouched.txt".into())
        .expect("untouched entry")
        .stat;
    assert_eq!(
        after_stat, before_stat,
        "untouched entry Stat metadata must be preserved across apply_sparse_plan"
    );

    // 4. Non-empty submodule directory blocks removal; empty submodule directory removes cleanly.
    fs::write(repo_dir.join("libs/submod/local.txt"), "dirty\n").unwrap();
    let dirty_err = sparse_checkout_trees(&opened, submod_tree, base_tree).unwrap_err();
    assert!(
        dirty_err.to_string().contains("non-empty submodule"),
        "expected non-empty submodule refusal, got: {dirty_err}"
    );
    fs::remove_file(repo_dir.join("libs/submod/local.txt")).unwrap();
    sparse_checkout_trees(&opened, submod_tree, base_tree).unwrap();
    assert!(!repo_dir.join("libs/submod").exists());

    // 5. Guard against symlinked parent directories during sparse_checkout_trees & merge_clean_into_index.
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, repo_dir.join("escape")).unwrap();
    let pwn_blob = opened.repo.write_blob(b"pwned\n").unwrap().detach();
    let mut escape_ed = opened.repo.edit_tree(base_tree).unwrap();
    escape_ed
        .upsert("escape/pwned.txt", EntryKind::Blob, pwn_blob)
        .unwrap();
    let escape_tree = escape_ed.write().unwrap().detach();
    let escape_commit = opened
        .repo
        .write_object(gix::objs::Commit {
            tree: escape_tree,
            parents: vec![base_commit.id].into(),
            author: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(1700000300, 0),
            },
            committer: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(1700000300, 0),
            },
            encoding: None,
            message: "escape\n".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();
    let sym_err = sparse_checkout_trees(&opened, base_tree, escape_tree).unwrap_err();
    assert!(
        sym_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal, got: {sym_err}"
    );
    assert!(!outside.join("pwned.txt").exists());
    let merge_sym_err = merge_clean_into_index(&opened, escape_commit).unwrap_err();
    assert!(
        merge_sym_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal in merge, got: {merge_sym_err}"
    );
    assert!(!outside.join("pwned.txt").exists());
    assert!(!opened.git_dir.join("MERGE_HEAD").exists());
    fs::remove_file(repo_dir.join("escape")).unwrap();

    // 6. Guard against `.git` (and case-variant `.GIT`) path components in raw Git trees!
    let evil_blob = opened.repo.write_blob(b"evil\n").unwrap().detach();
    let inner_tree = gix::objs::Tree {
        entries: vec![TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: "config".into(),
            oid: evil_blob,
        }],
    };
    let mut raw_inner = Vec::new();
    gix::objs::WriteTo::write_to(&inner_tree, &mut raw_inner).unwrap();
    let inner_tree_id =
        ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Tree, &raw_inner).unwrap();
    let dotgit_tree = gix::objs::Tree {
        entries: vec![TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: ".GIT".into(),
            oid: inner_tree_id,
        }],
    };
    let mut raw_dotgit = Vec::new();
    gix::objs::WriteTo::write_to(&dotgit_tree, &mut raw_dotgit).unwrap();
    let dotgit_tree_id =
        ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Tree, &raw_dotgit).unwrap();
    let dotgit_commit = opened
        .repo
        .write_object(gix::objs::Commit {
            tree: dotgit_tree_id,
            parents: vec![base_commit.id].into(),
            author: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(1700000400, 0),
            },
            committer: gix::actor::Signature {
                name: "Tester".into(),
                email: "tester@example.invalid".into(),
                time: gix::date::Time::new(1700000400, 0),
            },
            encoding: None,
            message: "dotgit\n".into(),
            extra_headers: Vec::new(),
        })
        .unwrap()
        .detach();

    let checkout_dotgit_err =
        sparse_checkout_trees(&opened, base_tree, dotgit_tree_id).unwrap_err();
    assert!(
        !checkout_dotgit_err.to_string().is_empty(),
        "expected .GIT/config checkout to fail closed"
    );
    let wt_dotgit = tmp.path().join("wt-dotgit");
    let wt_dotgit_err = add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-dotgit",
        &wt_dotgit,
        dotgit_commit,
        &committer,
        None,
    )
    .unwrap_err();
    assert!(
        !wt_dotgit_err.is_empty(),
        "expected .GIT/config worktree add to fail closed"
    );
    assert!(!wt_dotgit.exists());
}

#[test]
fn run_captured_streams_large_stdin_and_stdout_without_pipe_deadlock() {
    // 512 KiB comfortably exceeds the OS pipe buffer (64 KiB on Linux/macOS).
    let payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
    let cat_args = vec!["/bin/cat".to_string()];
    let res = run_captured(&cat_args, None, None, Some(&payload), false);
    assert_eq!(res.code, 0, "cat failed: {:?}", res.err);
    assert_eq!(res.stdout, payload);
    assert!(res.stderr.is_empty());

    // Early-exiting child that ignores large stdin must not hang or fail.
    let early_args = vec![
        "/bin/sh".to_string(),
        "-c".to_string(),
        "exit 0".to_string(),
    ];
    let early = run_captured(&early_args, None, None, Some(&payload), false);
    assert_eq!(early.code, 0, "early exit failed: {:?}", early.err);
}

#[test]
fn inspect_validates_literal_path_readability_and_emits_wt_unreadable() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    fs::create_dir_all(repo_dir.join("deep/sub")).unwrap();
    fs::write(repo_dir.join("content.txt"), "hello\n").unwrap();
    fs::write(repo_dir.join("other.txt"), "other\n").unwrap();
    fs::write(repo_dir.join("deep/sub/one.txt"), "tracked\n").unwrap();
    run_git(
        &repo_dir,
        &["add", "content.txt", "other.txt", "deep/sub/one.txt"],
    );
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // 1. Unrelated unreadable directory must not break scoped literal_paths.
    let unrelated = repo_dir.join("storage/secret");
    fs::create_dir_all(&unrelated).unwrap();
    fs::write(unrelated.join("blob"), "hidden\n").unwrap();
    fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o000)).unwrap();
    let (clean, _) = status_and_index_audit(&opened, true, Some(&["content.txt"])).unwrap();
    assert!(clean.is_empty(), "got unexpected changes: {clean:?}");

    // 2. Unreadable parent directory and mode-0444 parent of a requested literal path MUST fail.
    let hidden = repo_dir.join("hidden");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("precious"), "local\n").unwrap();
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
    let err_parent =
        status_and_index_audit(&opened, false, Some(&["hidden/precious"])).unwrap_err();
    assert!(
        err_parent.contains("inspect worktree directories"),
        "got: {err_parent}"
    );
    let err_prefix = status_and_index_audit(&opened, true, Some(&["hidden"])).unwrap_err();
    assert!(
        err_prefix.contains("inspect worktree directories"),
        "got: {err_prefix}"
    );

    let noexec = repo_dir.join("noexec");
    fs::create_dir(&noexec).unwrap();
    fs::write(noexec.join("file.txt"), "data\n").unwrap();
    fs::set_permissions(&noexec, fs::Permissions::from_mode(0o444)).unwrap();
    let err_noexec = status_and_index_audit(&opened, true, Some(&["noexec/file.txt"])).unwrap_err();
    assert!(
        err_noexec.contains("inspect worktree directories"),
        "got: {err_noexec}"
    );
    fs::set_permissions(&noexec, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&noexec).unwrap();

    // 3. Ignored unreadable parent is skipped only when include_ignored=false & untracked.
    fs::create_dir_all(opened.common_dir.join("info")).unwrap();
    fs::write(opened.common_dir.join("info/exclude"), "hidden/\ndeep/\n").unwrap();
    let (ign_skip, _) = status_and_index_audit(&opened, false, Some(&["hidden/precious"])).unwrap();
    assert!(ign_skip.is_empty());
    let err_ign_inc =
        status_and_index_audit(&opened, true, Some(&["hidden/precious"])).unwrap_err();
    assert!(
        err_ign_inc.contains("inspect worktree directories"),
        "got: {err_ign_inc}"
    );
    fs::set_permissions(&hidden, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&hidden).unwrap();

    // 4. Tracked nested unreadable directory under ignored ancestor MUST fail even when include_ignored=false!
    let deep_sub = repo_dir.join("deep/sub");
    fs::set_permissions(&deep_sub, fs::Permissions::from_mode(0o000)).unwrap();
    let err_deep_file =
        status_and_index_audit(&opened, false, Some(&["deep/sub/one.txt"])).unwrap_err();
    assert!(
        err_deep_file.contains("inspect worktree directories"),
        "got: {err_deep_file}"
    );
    let err_deep_dir = status_and_index_audit(&opened, false, Some(&["deep"])).unwrap_err();
    assert!(
        err_deep_dir.contains("inspect worktree directories"),
        "got: {err_deep_dir}"
    );
    fs::set_permissions(&deep_sub, fs::Permissions::from_mode(0o755)).unwrap();

    // Restore unrelated dir so we can also test full-worktree status with unreadable files.
    fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(repo_dir.join("storage")).unwrap();

    // 5. Unreadable tracked regular file emits STATUS_WT_UNREADABLE cleanly (both scoped & full)
    //    alongside other modified, staged, and unreadable untracked files!
    let content_path = repo_dir.join("content.txt");
    fs::write(&content_path, "world\n").unwrap(); // same size as "hello\n"
    run_git(&repo_dir, &["add", "content.txt"]); // staged modification too!
    fs::set_permissions(&content_path, fs::Permissions::from_mode(0o000)).unwrap();
    fs::write(repo_dir.join("other.txt"), "dirty-other\n").unwrap();
    let untracked_secret = repo_dir.join("untracked-secret.txt");
    fs::write(&untracked_secret, "nope\n").unwrap();
    fs::set_permissions(&untracked_secret, fs::Permissions::from_mode(0o000)).unwrap();

    let (scoped, _) = status_and_index_audit(&opened, false, Some(&["content.txt"])).unwrap();
    assert_eq!(scoped.len(), 1, "got: {scoped:?}");
    assert_eq!(scoped[0].path, "content.txt");
    assert_ne!(scoped[0].status & STATUS_WT_UNREADABLE, 0);
    assert_ne!(scoped[0].status & STATUS_INDEX_MODIFIED, 0);
    assert!(describe_changes(&scoped).contains("unreadable"));

    let (full, _) = status_and_index_audit(&opened, false, None).unwrap();
    let by_path: BTreeMap<_, _> = full.iter().map(|c| (c.path.as_str(), c.status)).collect();
    assert_ne!(by_path["content.txt"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(by_path["content.txt"] & STATUS_INDEX_MODIFIED, 0);
    assert_ne!(by_path["other.txt"] & STATUS_WT_MODIFIED, 0);
    assert_ne!(by_path["untracked-secret.txt"] & STATUS_WT_NEW, 0);
    assert_ne!(by_path["untracked-secret.txt"] & STATUS_WT_UNREADABLE, 0);

    // Cleanup permissions so TempDir removes cleanly.
    fs::set_permissions(&content_path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&untracked_secret, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn status_and_index_audit_detects_unreadable_tracked_files_under_trustctime_false_and_preserves_scoped_boundaries()
 {
    if is_root() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    run_git(&repo_dir, &["config", "core.trustctime", "false"]);

    fs::create_dir_all(repo_dir.join("sub")).unwrap();
    fs::create_dir_all(repo_dir.join("sub-other")).unwrap();
    fs::write(repo_dir.join("root.txt"), "root\n").unwrap();
    fs::write(repo_dir.join("sub/a.txt"), "alpha\n").unwrap();
    fs::write(repo_dir.join("sub/b.txt"), "beta\n").unwrap();
    fs::write(repo_dir.join("sub-other/c.txt"), "gamma\n").unwrap();
    run_git(
        &repo_dir,
        &[
            "add",
            "root.txt",
            "sub/a.txt",
            "sub/b.txt",
            "sub-other/c.txt",
        ],
    );
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

    // Unreadable sibling directory outside literal_paths scope must remain untouched.
    let locked_sibling = repo_dir.join("unrelated/locked");
    fs::create_dir_all(&locked_sibling).unwrap();
    fs::write(locked_sibling.join("secret"), "x\n").unwrap();
    fs::set_permissions(&locked_sibling, fs::Permissions::from_mode(0o000)).unwrap();

    let (clean_scoped, _) =
        status_and_index_audit(&opened, true, Some(&["root.txt", "sub/a.txt"])).unwrap();
    assert!(
        clean_scoped.is_empty(),
        "expected clean scoped status, got: {clean_scoped:?}"
    );

    // chmod 000 on unmodified tracked files must emit STATUS_WT_UNREADABLE even when
    // core.trustctime=false (mtime/size/ino are unchanged!).
    let root_path = repo_dir.join("root.txt");
    let sub_a_path = repo_dir.join("sub/a.txt");
    let sub_b_path = repo_dir.join("sub/b.txt");
    fs::set_permissions(&root_path, fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(&sub_a_path, fs::Permissions::from_mode(0o000)).unwrap();
    // Write-only (mode 0200): owner read bit cleared.
    fs::set_permissions(&sub_b_path, fs::Permissions::from_mode(0o200)).unwrap();

    // Scoped exact file lookup must not collapse root-level pathspecs to "" and fail on sibling dir.
    let (scoped_root, _) =
        status_and_index_audit(&opened, true, Some(&["root.txt", "nonexistent.txt"])).unwrap();
    assert_eq!(scoped_root.len(), 1, "got: {scoped_root:?}");
    assert_eq!(scoped_root[0].path, "root.txt");
    assert_ne!(scoped_root[0].status & STATUS_WT_UNREADABLE, 0);

    // Scoped directory prefix must find tracked files under `sub/` without touching `sub-other/` or sibling dir.
    let (scoped_dir, _) = status_and_index_audit(&opened, false, Some(&["sub"])).unwrap();
    let scoped_dir_map: BTreeMap<_, _> = scoped_dir
        .iter()
        .map(|c| (c.path.as_str(), c.status))
        .collect();
    assert_eq!(scoped_dir_map.len(), 2, "got: {scoped_dir:?}");
    assert_ne!(scoped_dir_map["sub/a.txt"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(scoped_dir_map["sub/b.txt"] & STATUS_WT_UNREADABLE, 0);

    // Overlapping and duplicate literal pathspecs must deduplicate cleanly.
    let (scoped_overlap, _) =
        status_and_index_audit(&opened, false, Some(&["sub", "sub/a.txt", "sub/a.txt"])).unwrap();
    assert_eq!(scoped_overlap, scoped_dir);

    // Sibling prefix (`sub-other/c.txt`) remains clean and does not collide with `sub`.
    let (scoped_other, _) =
        status_and_index_audit(&opened, false, Some(&["sub-other/c.txt"])).unwrap();
    assert!(
        scoped_other.is_empty(),
        "expected sub-other/c.txt clean, got: {scoped_other:?}"
    );

    // Restore & remove unrelated locked directory, then verify full worktree scan.
    fs::set_permissions(&locked_sibling, fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(repo_dir.join("unrelated")).unwrap();

    let (full, _) = status_and_index_audit(&opened, false, None).unwrap();
    let full_map: BTreeMap<_, _> = full.iter().map(|c| (c.path.as_str(), c.status)).collect();
    assert_eq!(full_map.len(), 3, "got: {full:?}");
    assert_ne!(full_map["root.txt"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(full_map["sub/a.txt"] & STATUS_WT_UNREADABLE, 0);
    assert_ne!(full_map["sub/b.txt"] & STATUS_WT_UNREADABLE, 0);
    assert!(!full_map.contains_key("sub-other/c.txt"));

    // Cleanup permissions so TempDir removes cleanly.
    fs::set_permissions(&root_path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&sub_a_path, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&sub_b_path, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn add_attached_worktree_writes_initial_head_reflog_respecting_log_all_ref_updates() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Reflog Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "reflog@example.invalid"],
    );
    fs::write(repo_dir.join("a.txt"), "hello\n").unwrap();
    run_git(&repo_dir, &["add", "a.txt"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);
    run_git(&repo_dir, &["branch", "b1"]);
    run_git(&repo_dir, &["branch", "b2"]);
    let tip = run_git(&repo_dir, &["rev-parse", "HEAD"])
        .trim()
        .to_string();

    let env = clean_env(tmp.path());

    // 1. Default (core.logAllRefUpdates unset -> enabled for non-bare worktree): logs/HEAD written.
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let wt1 = tmp.path().join("wt1");
    add_attached_worktree(&opened, &env, "wt1", &wt1, "refs/heads/b1").unwrap();
    let head_log1 = opened.common_dir.join("worktrees/wt1/logs/HEAD");
    assert!(head_log1.is_file(), "expected initial logs/HEAD reflog");
    let log_text = fs::read_to_string(&head_log1).unwrap();
    assert!(log_text.contains(&tip), "log missing tip: {log_text}");
    assert!(
        log_text.contains("Reflog Tester <reflog@example.invalid>"),
        "log missing actor: {log_text}"
    );
    let git_reflog = run_git(&wt1, &["reflog", "show", "HEAD"]);
    assert!(
        git_reflog.contains("HEAD@{0}"),
        "git reflog could not parse initial HEAD reflog: {git_reflog}"
    );

    // 2. core.logAllRefUpdates = false -> logs/HEAD MUST NOT be created.
    run_git(&repo_dir, &["config", "core.logAllRefUpdates", "false"]);
    let opened_no_log = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let wt2 = tmp.path().join("wt2");
    add_attached_worktree(&opened_no_log, &env, "wt2", &wt2, "refs/heads/b2").unwrap();
    assert!(
        !opened_no_log
            .common_dir
            .join("worktrees/wt2/logs/HEAD")
            .exists(),
        "logs/HEAD must not be created when core.logAllRefUpdates=false"
    );
}

#[test]
fn store_committed_topics_includes_legacy_prefixes_and_store_artifacts_rejects_batch_duplicates() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );
    fs::write(repo_dir.join("README.md"), "hi\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let mut store =
        TaskStore::init(&opened, &env, "TASKS", Some("main"), &test_sig_env(), false).unwrap();

    // Commit a TASKS-1 ticket, legacy-prefix tickets (active + archived), and non-ticket files.
    store
        .commit_changes(
            &[
                (
                    "TASKS-1 Real.md",
                    b"# TASKS-1: Real\n\nStatus: active\nTopic: real-topic\n\n## Description\n\nBody.\n",
                ),
                (
                    "OTHER-1 Legacy.md",
                    b"# OTHER-1: Legacy\n\nStatus: active\nTopic: legacy-topic\n\n## Description\n\nBody.\n",
                ),
                (
                    "archive/0/OTHER-3 Archived.md",
                    b"# OTHER-3: Archived\n\nStatus: done\nTopic: legacy-archived\n",
                ),
                ("notes.md", b"\xff\xfeTopic: ignored-non-ticket\n"),
            ],
            &[],
            "add mixed prefix files",
            &test_sig_env(),
        )
        .unwrap();

    // 1. committed_topics must protect all valid ticket prefixes (including legacy prefixes)
    //    while ignoring non-ticket files.
    let topics = store.committed_topics().unwrap();
    assert_eq!(topics.len(), 3, "unexpected topics: {topics:?}");
    assert_eq!(
        topics.get("real-topic").map(String::as_str),
        Some("TASKS-1")
    );
    assert_eq!(
        topics.get("legacy-topic").map(String::as_str),
        Some("OTHER-1")
    );
    assert_eq!(
        topics.get("legacy-archived").map(String::as_str),
        Some("OTHER-3")
    );

    // A legacy-prefix ticket with invalid UTF-8 content must fail closed in committed_topics.
    store
        .commit_changes(
            &[("OTHER-2 InvalidUtf8.md", b"\xff\xfeTopic: bad\n")],
            &[],
            "add invalid utf8 legacy ticket",
            &test_sig_env(),
        )
        .unwrap();
    let utf8_err = store.committed_topics().unwrap_err();
    assert!(
        utf8_err.contains("OTHER-2 InvalidUtf8.md") && utf8_err.contains("task must be UTF-8"),
        "expected fail-closed UTF-8 error for legacy-prefix ticket, got: {utf8_err}"
    );
    store
        .commit_changes(
            &[],
            &["OTHER-2 InvalidUtf8.md"],
            "remove invalid utf8 legacy ticket",
            &test_sig_env(),
        )
        .unwrap();

    // 2. store_artifacts must reject duplicate filenames within a single batch before committing.
    let task = store.read(1).unwrap();
    let head_before = store.head_id;
    let dup_err = store
        .store_artifacts(
            &task,
            &[
                ("report.txt".to_string(), b"first".to_vec()),
                ("report.txt".to_string(), b"second".to_vec()),
            ],
            &test_sig_env(),
        )
        .unwrap_err();
    assert!(
        dup_err.contains("duplicate artifact name"),
        "expected duplicate artifact error, got: {dup_err}"
    );
    assert_eq!(store.head_id, head_before);
    assert!(store.artifacts(&task).unwrap().is_empty());
}

#[test]
fn build_status_report_rejects_symlink_fifo_and_invalid_session_headers() {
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
fn ensure_task_worktree_creates_dot_agent_worktrees_unique_dir_and_keeps_primary_clean() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = fs::canonicalize(init_tasks_repo(&tmp)).unwrap();
    let env = clean_env(tmp.path());

    // Mirror global Git ignore / Go workflow_test.go convention for `.agent-worktrees/`
    // (intentionally NOT ignoring `agent-worktrees/` without a leading dot).
    let info_dir = repo_dir.join(".git/info");
    fs::create_dir_all(&info_dir).unwrap();
    fs::write(info_dir.join("exclude"), "/tasks/\n/.agent-worktrees/\n").unwrap();

    create_task_record(&repo_dir, &env, "T", 1, "Worktree placement", None);
    create_task_record(&repo_dir, &env, "T", 2, "Collision avoidance", None);
    create_task_record(&repo_dir, &env, "T", 3, "Legacy linked checkout", None);
    create_task_record(&repo_dir, &env, "T", 4, "Retained unmerged branch", None);

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();

    let expected_parent = repo_dir.join(".agent-worktrees");
    assert_eq!(planned_worktree_parent(&opened), expected_parent);
    assert_eq!(
        default_task_worktree_dir(&opened, "T-1"),
        expected_parent.join("t-1")
    );

    // 1. Auto-created worktree lives under `.agent-worktrees/t-1-<suffix>` with matching branch.
    let task1 = store.read(1).unwrap();
    let wt1 = ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    assert!(
        !repo_dir.join("agent-worktrees").exists(),
        "must not create un-dotted agent-worktrees/ in primary checkout"
    );
    let parent_meta = fs::symlink_metadata(&expected_parent).unwrap();
    assert!(parent_meta.file_type().is_dir());
    assert!(!parent_meta.file_type().is_symlink());
    let parent_mode = parent_meta.permissions().mode() & 0o777;
    assert_eq!(parent_mode & 0o700, 0o700);
    assert_eq!(parent_mode & !0o755, 0);

    assert_eq!(wt1.parent(), Some(expected_parent.as_path()));
    let wt1_name = wt1.file_name().unwrap().to_str().unwrap().to_owned();
    assert!(
        wt1_name.starts_with("t-1-") && wt1_name.len() > "t-1-".len(),
        "expected unique t-1-<suffix> dir name, got {wt1_name:?}"
    );
    let wt1_open = open_fail_closed(&wt1, &env, &OpenHooks::default()).unwrap();
    let wt1_head = read_head(&wt1_open).unwrap();
    let expected_branch1 = format!("refs/heads/task/{wt1_name}");
    assert_eq!(wt1_head.branch.as_deref(), Some(expected_branch1.as_str()));

    // Primary checkout remains clean in both `git status` and internal status audit.
    let git_status = run_git(&repo_dir, &["status", "--porcelain"]);
    assert!(
        git_status.trim().is_empty(),
        "primary git status should be clean, got: {git_status:?}"
    );
    let (changes, audit) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(
        changes.is_empty() && !audit.has_conflicts,
        "internal status audit should be clean, got: {changes:?}"
    );

    // 2. Subsequent ensure_task_worktree and find_task_worktree reuse the existing checkout.
    let found1 = find_task_worktree(&opened, &env, "T-1").unwrap().unwrap();
    assert_eq!(found1.0, wt1_name);
    assert_eq!(
        fs::canonicalize(&found1.1).unwrap(),
        fs::canonicalize(&wt1).unwrap()
    );
    let wt1_again =
        ensure_task_worktree(&opened, &env, &store, &task1, None, &test_sig_env()).unwrap();
    assert_eq!(
        fs::canonicalize(&wt1_again).unwrap(),
        fs::canonicalize(&wt1).unwrap()
    );

    // 3. Collision-free naming coexists safely with a pre-existing directory under `.agent-worktrees/`.
    let pre_existing = expected_parent.join("t-2");
    fs::create_dir(&pre_existing).unwrap();
    fs::write(pre_existing.join("sentinel.txt"), b"keep me").unwrap();
    let task2 = store.read(2).unwrap();
    let wt2 = ensure_task_worktree(&opened, &env, &store, &task2, None, &test_sig_env()).unwrap();
    assert_ne!(wt2, pre_existing);
    assert_eq!(wt2.parent(), Some(expected_parent.as_path()));
    assert!(pre_existing.join("sentinel.txt").is_file());

    // 4. Existing linked checkout on legacy unsuffixed branch (`refs/heads/task/t-3`) is preserved & reused.
    run_git(&repo_dir, &["branch", "task/t-3", "main"]);
    let legacy_wt = tmp.path().join("legacy-t-3");
    run_git(
        &repo_dir,
        &["worktree", "add", legacy_wt.to_str().unwrap(), "task/t-3"],
    );
    let task3 = store.read(3).unwrap();
    let found3 = find_task_worktree(&opened, &env, "T-3").unwrap().unwrap();
    assert_eq!(
        fs::canonicalize(&found3.1).unwrap(),
        fs::canonicalize(&legacy_wt).unwrap()
    );
    let wt3 = ensure_task_worktree(&opened, &env, &store, &task3, None, &test_sig_env()).unwrap();
    assert_eq!(
        fs::canonicalize(&wt3).unwrap(),
        fs::canonicalize(&legacy_wt).unwrap()
    );

    // 5. Merging from inside the suffixed worktree (without NUMBER) merges cleanly,
    //    keeps the checkout while cwd is inside it, and `apply_cleanup` from `repo_dir` removes it.
    fs::write(wt1.join("feature.txt"), b"hello from suffixed wt\n").unwrap();
    run_git(&wt1, &["add", "feature.txt"]);
    run_git(&wt1, &["commit", "-m", "add feature"]);
    {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut ctx = CliContext {
            cwd: wt1.clone(),
            env: env.clone(),
            sig_env: test_sig_env(),
            xdg_config_home: None,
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
        let code = run_cli(&["merge".to_string()], &mut ctx);
        let err_str = String::from_utf8_lossy(&err);
        assert_eq!(code, 0, "merge from suffixed worktree failed: {err_str}");
        assert!(
            err_str.contains("Kept checkout") && err_str.contains("current directory is inside"),
            "expected Kept checkout notice when merging from inside worktree, got: {err_str}"
        );
    }
    assert!(
        wt1.exists(),
        "suffixed task worktree must be kept when cwd is inside it"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("feature.txt")).unwrap(),
        "hello from suffixed wt\n"
    );

    let opened_after = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store_after = TaskStore::open(&opened_after, &env).unwrap();
    let mut preview_out = Vec::new();
    let preview_removals = run_cleanup(
        &repo_dir,
        &opened_after,
        &env,
        &store_after.config.prefix,
        Some(1),
        false,
        &test_sig_env(),
        &mut preview_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    let preview_str = String::from_utf8(preview_out).unwrap();
    let expected_short = expected_branch1
        .strip_prefix("refs/heads/")
        .unwrap_or(&expected_branch1);
    assert_eq!(preview_removals, 2, "got: {preview_str}");
    assert!(
        preview_str.contains(&format!("Would remove branch {expected_short}")),
        "got: {preview_str}"
    );
    let mut cleanup_out = Vec::new();
    apply_cleanup(
        &repo_dir,
        &opened_after,
        &env,
        &store_after.config.prefix,
        Some(1),
        &test_sig_env(),
        &mut cleanup_out,
        Presentation::new(false, None, None, 0),
    )
    .unwrap();
    assert!(
        !wt1.exists(),
        "suffixed task worktree should be removed by apply_cleanup from repo_dir"
    );
    assert!(
        !opened.common_dir.join("worktrees").join(&wt1_name).exists(),
        "suffixed worktree admin dir should be removed by apply_cleanup"
    );
    assert!(reference_exact(&opened_after, &expected_branch1).is_err());

    // 6. Resuming a retained unmerged branch allocates a new collision-free checkout on that branch.
    let task4 = store_after.read(4).unwrap();
    let wt4_first = ensure_task_worktree(
        &opened_after,
        &env,
        &store_after,
        &task4,
        None,
        &test_sig_env(),
    )
    .unwrap();
    let wt4_first_open = open_fail_closed(&wt4_first, &env, &OpenHooks::default()).unwrap();
    let retained_branch = read_head(&wt4_first_open).unwrap().branch.unwrap();
    fs::write(wt4_first.join("wip.txt"), b"unmerged wip\n").unwrap();
    run_git(&wt4_first, &["add", "wip.txt"]);
    run_git(&wt4_first, &["commit", "-m", "wip"]);
    run_git(
        &repo_dir,
        &["worktree", "remove", wt4_first.to_str().unwrap()],
    );
    assert!(!wt4_first.exists());

    let wt4_second = ensure_task_worktree(
        &opened_after,
        &env,
        &store_after,
        &task4,
        None,
        &test_sig_env(),
    )
    .unwrap();
    assert_eq!(wt4_second.parent(), Some(expected_parent.as_path()));
    let wt4_second_open = open_fail_closed(&wt4_second, &env, &OpenHooks::default()).unwrap();
    assert_eq!(
        read_head(&wt4_second_open).unwrap().branch.as_deref(),
        Some(retained_branch.as_str())
    );
    assert_eq!(
        fs::read_to_string(wt4_second.join("wip.txt")).unwrap(),
        "unmerged wip\n"
    );
}

#[test]
fn ensure_task_worktree_refuses_symlink_and_non_directory_parent() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = fs::canonicalize(init_tasks_repo(&tmp)).unwrap();
    let env = clean_env(tmp.path());
    create_task_record(&repo_dir, &env, "T", 1, "Symlink refusal", None);

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let store = TaskStore::open(&opened, &env).unwrap();
    let task = store.read(1).unwrap();
    let dot_parent = repo_dir.join(".agent-worktrees");

    // 1. Symlink pointing to an existing outside directory must be refused before branch creation.
    let outside = tmp.path().join("outside-target");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &dot_parent).unwrap();
    let err =
        ensure_task_worktree(&opened, &env, &store, &task, None, &test_sig_env()).unwrap_err();
    assert!(
        err.contains("must not be a symlink"),
        "expected symlink refusal, got: {err}"
    );
    assert!(
        fs::read_dir(&outside).unwrap().next().is_none(),
        "outside symlink target must remain untouched"
    );
    assert!(
        references_with_prefix(&opened, "refs/heads/task/")
            .unwrap()
            .is_empty(),
        "no task branch may be created when .agent-worktrees validation fails"
    );
    fs::remove_file(&dot_parent).unwrap();

    // 2. Dangling symlink must also be refused.
    symlink(tmp.path().join("missing-target"), &dot_parent).unwrap();
    let err =
        ensure_task_worktree(&opened, &env, &store, &task, None, &test_sig_env()).unwrap_err();
    assert!(
        err.contains("must not be a symlink"),
        "expected dangling symlink refusal, got: {err}"
    );
    assert!(
        references_with_prefix(&opened, "refs/heads/task/")
            .unwrap()
            .is_empty()
    );
    fs::remove_file(&dot_parent).unwrap();

    // 3. Regular file at `.agent-worktrees` must be refused.
    fs::write(&dot_parent, b"not a directory").unwrap();
    let err =
        ensure_task_worktree(&opened, &env, &store, &task, None, &test_sig_env()).unwrap_err();
    assert!(
        err.contains("must be a directory"),
        "expected non-directory refusal, got: {err}"
    );
    assert!(
        references_with_prefix(&opened, "refs/heads/task/")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn sparse_merge_preflight_refuses_symlinked_parents_before_reading_and_handles_symlink_to_dir() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::create_dir_all(repo_dir.join("sub")).unwrap();
    fs::write(repo_dir.join("sub/file.txt"), "base\n").unwrap();
    fs::create_dir_all(repo_dir.join("nested/deep")).unwrap();
    fs::write(repo_dir.join("nested/deep/gone.txt"), "remove me\n").unwrap();
    fs::write(repo_dir.join("nested/keep.txt"), "keep me\n").unwrap();
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    // Branch that modifies sub/file.txt, adds escape/pwned.txt, and removes nested/deep/gone.txt.
    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::write(repo_dir.join("sub/file.txt"), "theirs\n").unwrap();
    fs::create_dir_all(repo_dir.join("escape")).unwrap();
    fs::write(repo_dir.join("escape/pwned.txt"), "pwned\n").unwrap();
    fs::remove_file(repo_dir.join("nested/deep/gone.txt")).unwrap();
    run_git(&repo_dir, &["add", "-A"]);
    run_git(&repo_dir, &["commit", "-m", "theirs"]);
    let theirs_id =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    run_git(&repo_dir, &["checkout", "main"]);
    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let base_tree = opened
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let theirs_tree = opened
        .repo
        .find_commit(theirs_id)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // 1. Replace tracked `sub` directory with a symlink pointing to an external
    //    directory containing a dirty file (and also a FIFO / unreadable file).
    //    Preflight MUST reject the symlinked parent BEFORE reading `sub/file.txt`.
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file.txt"), "outside-secret-dirty\n").unwrap();
    fs::remove_dir_all(repo_dir.join("sub")).unwrap();
    symlink(&outside, repo_dir.join("sub")).unwrap();

    let checkout_err = sparse_checkout_trees(&opened, base_tree, theirs_tree).unwrap_err();
    assert!(
        checkout_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal before reading sub/file.txt, got: {checkout_err}"
    );
    let merge_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        merge_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal in merge before reading sub/file.txt, got: {merge_err}"
    );
    assert!(!opened.git_dir.join("MERGE_HEAD").exists());

    // Even if the external target at sub/file.txt is a FIFO (which would block
    // or report changed file type if traversed), preflight refuses the symlinked
    // parent immediately without touching it.
    fs::remove_file(outside.join("file.txt")).unwrap();
    make_fifo(&outside.join("file.txt"));
    let fifo_err = sparse_checkout_trees(&opened, base_tree, theirs_tree).unwrap_err();
    assert!(
        fifo_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal for FIFO behind symlinked parent, got: {fifo_err}"
    );
    fs::remove_file(outside.join("file.txt")).unwrap();

    // Restore real `sub/file.txt`.
    fs::remove_file(repo_dir.join("sub")).unwrap();
    fs::create_dir(repo_dir.join("sub")).unwrap();
    fs::write(repo_dir.join("sub/file.txt"), "base\n").unwrap();

    // 2. Untracked symlink `escape` pointing to an outside directory that ALREADY
    //    contains `pwned.txt` MUST still fail with "symlinked parent" rather than
    //    probing the outside directory and reporting an untracked file collision.
    fs::write(outside.join("pwned.txt"), "outside-existing\n").unwrap();
    symlink(&outside, repo_dir.join("escape")).unwrap();
    let escape_checkout_err = sparse_checkout_trees(&opened, base_tree, theirs_tree).unwrap_err();
    assert!(
        escape_checkout_err.to_string().contains("symlinked parent"),
        "expected symlinked parent refusal without probing outside/pwned.txt, got: {escape_checkout_err}"
    );
    let escape_merge_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        escape_merge_err.to_string().contains("symlinked parent"),
        "expected merge symlinked parent refusal without probing outside/pwned.txt, got: {escape_merge_err}"
    );
    assert_eq!(
        fs::read_to_string(outside.join("pwned.txt")).unwrap(),
        "outside-existing\n"
    );
    fs::remove_file(repo_dir.join("escape")).unwrap();

    // 3. Clean checkout succeeds and prunes empty parent dir `nested/deep` while
    //    preserving non-empty ancestor `nested`.
    sparse_checkout_trees(&opened, base_tree, theirs_tree).unwrap();
    assert!(!repo_dir.join("nested/deep").exists());
    assert!(repo_dir.join("nested/keep.txt").is_file());
    assert_eq!(
        fs::read_to_string(repo_dir.join("escape/pwned.txt")).unwrap(),
        "pwned\n"
    );

    // 4. Legitimate tracked symlink-to-directory transition (`linkdir` -> `linkdir/new.txt`)
    //    MUST NOT traverse the symlink into `outside` (even if `outside/new.txt` exists)
    //    and MUST replace `linkdir` cleanly inside the worktree.
    let sym_repo = tmp.path().join("sym-to-dir");
    fs::create_dir(&sym_repo).unwrap();
    run_git(&sym_repo, &["init", "-b", "main"]);
    fs::write(outside.join("new.txt"), "outside-untouched\n").unwrap();
    symlink(&outside, sym_repo.join("linkdir")).unwrap();
    run_git(&sym_repo, &["add", "linkdir"]);
    run_git(&sym_repo, &["commit", "-m", "tracked symlink"]);
    let sym_base_tree = open_fail_closed(&sym_repo, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&sym_repo, &["checkout", "-b", "replace-with-dir"]);
    fs::remove_file(sym_repo.join("linkdir")).unwrap();
    fs::create_dir(sym_repo.join("linkdir")).unwrap();
    fs::write(sym_repo.join("linkdir/new.txt"), "inside-worktree\n").unwrap();
    run_git(&sym_repo, &["add", "-A"]);
    run_git(&sym_repo, &["commit", "-m", "replace symlink with dir"]);
    let sym_target_tree = open_fail_closed(&sym_repo, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&sym_repo, &["checkout", "main"]);
    let sym_opened = open_fail_closed(&sym_repo, &env, &OpenHooks::default()).unwrap();
    sparse_checkout_trees(&sym_opened, sym_base_tree, sym_target_tree).unwrap();
    assert!(
        fs::symlink_metadata(sym_repo.join("linkdir"))
            .unwrap()
            .file_type()
            .is_dir()
    );
    assert_eq!(
        fs::read_to_string(sym_repo.join("linkdir/new.txt")).unwrap(),
        "inside-worktree\n"
    );
    assert_eq!(
        fs::read_to_string(outside.join("new.txt")).unwrap(),
        "outside-untouched\n"
    );
}

#[test]
fn merge_clean_into_index_refuses_symlink_fifo_and_dir_merge_head() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("shared.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    run_git(&repo_dir, &["add", "shared.txt"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::write(
        repo_dir.join("shared.txt"),
        "one\ntwo\nthree\nfour\ntheirs\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "shared.txt"]);
    run_git(&repo_dir, &["commit", "-m", "theirs"]);
    let theirs_id =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();

    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(
        repo_dir.join("shared.txt"),
        "ours\ntwo\nthree\nfour\nfive\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "shared.txt"]);
    run_git(&repo_dir, &["commit", "-m", "ours"]);

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let merged_blob_id = gix::objs::compute_hash(
        opened.repo.object_hash(),
        gix::objs::Kind::Blob,
        b"ours\ntwo\nthree\nfour\ntheirs\n",
    )
    .unwrap();
    let idx_before = fs::read(opened.git_dir.join("index")).unwrap();
    let merge_head_path = opened.git_dir.join("MERGE_HEAD");

    // 1. Symlink pointing to an existing external file must be refused without
    //    modifying the target, index, worktree, or live ODB.
    let outside_target = tmp.path().join("outside-target.txt");
    fs::write(&outside_target, "do-not-overwrite\n").unwrap();
    symlink(&outside_target, &merge_head_path).unwrap();
    let sym_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        sym_err.to_string().contains("MERGE_HEAD")
            && sym_err.to_string().contains("not a regular file"),
        "expected MERGE_HEAD regular-file refusal, got: {sym_err}"
    );
    assert_eq!(
        fs::read_to_string(&outside_target).unwrap(),
        "do-not-overwrite\n"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("shared.txt")).unwrap(),
        "ours\ntwo\nthree\nfour\nfive\n"
    );
    assert_eq!(idx_before, fs::read(opened.git_dir.join("index")).unwrap());
    assert!(
        opened
            .repo
            .try_find_object(merged_blob_id)
            .unwrap()
            .is_none(),
        "merged blob must not leak into real ODB on MERGE_HEAD refusal"
    );
    fs::remove_file(&merge_head_path).unwrap();

    // 2. Dangling symlink must be refused without creating its target.
    let outside_absent = tmp.path().join("outside-absent.txt");
    symlink(&outside_absent, &merge_head_path).unwrap();
    let dangling_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        dangling_err.to_string().contains("not a regular file"),
        "expected dangling MERGE_HEAD refusal, got: {dangling_err}"
    );
    assert!(fs::symlink_metadata(&outside_absent).is_err());
    fs::remove_file(&merge_head_path).unwrap();

    // 3. Pre-existing FIFO must be refused immediately without blocking.
    make_fifo(&merge_head_path);
    let fifo_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        fifo_err.to_string().contains("not a regular file"),
        "expected FIFO MERGE_HEAD refusal, got: {fifo_err}"
    );
    fs::remove_file(&merge_head_path).unwrap();

    // 4. Pre-existing directory must be refused.
    fs::create_dir(&merge_head_path).unwrap();
    let dir_err = merge_clean_into_index(&opened, theirs_id).unwrap_err();
    assert!(
        dir_err.to_string().contains("not a regular file"),
        "expected directory MERGE_HEAD refusal, got: {dir_err}"
    );
    fs::remove_dir(&merge_head_path).unwrap();

    // 5. Once cleared, clean merge writes MERGE_HEAD as a regular file and updates worktree.
    merge_clean_into_index(&opened, theirs_id).unwrap();
    assert!(
        fs::symlink_metadata(&merge_head_path)
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(&merge_head_path).unwrap(),
        format!("{theirs_id}\n")
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("shared.txt")).unwrap(),
        "ours\ntwo\nthree\nfour\ntheirs\n"
    );
}

#[test]
fn sparse_checkout_and_merge_support_file_to_directory_and_directory_to_file_transitions() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env(tmp.path());
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep.txt"), "outside-untouched\n").unwrap();

    // 1. Clean file-to-directory AND directory-to-file transitions in both
    //    `sparse_checkout_trees` and `merge_clean_into_index`, including nested
    //    paths, simultaneous swaps, empty subdirs, and tracked symlinks inside
    //    a replaced directory.
    let repo_dir = tmp.path().join("transitions");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("shared.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    fs::write(repo_dir.join("f2d"), "was-a-file\n").unwrap();
    fs::create_dir_all(repo_dir.join("nested")).unwrap();
    fs::write(repo_dir.join("nested/item"), "nested-file\n").unwrap();
    fs::create_dir_all(repo_dir.join("d2f/sub")).unwrap();
    fs::write(repo_dir.join("d2f/bar"), "dir-bar\n").unwrap();
    fs::write(repo_dir.join("d2f/sub/baz"), "dir-baz\n").unwrap();
    symlink(&outside, repo_dir.join("d2f/link")).unwrap();
    run_git(&repo_dir, &["add", "-A"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    let base_tree = open_fail_closed(&repo_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Create `theirs` branch replacing file->dir and dir->file while also
    // making a non-conflicting edit to `shared.txt`.
    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::write(
        repo_dir.join("shared.txt"),
        "one\ntwo\nthree\nfour\ntheirs\n",
    )
    .unwrap();
    fs::remove_file(repo_dir.join("f2d")).unwrap();
    fs::create_dir_all(repo_dir.join("f2d/sub")).unwrap();
    fs::write(repo_dir.join("f2d/bar"), "now-in-dir\n").unwrap();
    fs::write(repo_dir.join("f2d/sub/leaf"), "deep-leaf\n").unwrap();

    fs::remove_file(repo_dir.join("nested/item")).unwrap();
    fs::create_dir_all(repo_dir.join("nested/item/deep")).unwrap();
    fs::write(repo_dir.join("nested/item/deep/leaf.txt"), "nested-dir\n").unwrap();

    fs::remove_dir_all(repo_dir.join("d2f")).unwrap();
    fs::write(repo_dir.join("d2f"), "now-a-file\n").unwrap();
    run_git(&repo_dir, &["add", "-A"]);
    run_git(&repo_dir, &["commit", "-m", "theirs transitions"]);
    let theirs_id =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    let theirs_tree = open_fail_closed(&repo_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Advance `main` with a non-conflicting edit to `shared.txt`.
    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(
        repo_dir.join("shared.txt"),
        "ours\ntwo\nthree\nfour\nfive\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "shared.txt"]);
    run_git(&repo_dir, &["commit", "-m", "ours"]);
    let ours_tree = open_fail_closed(&repo_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // 1a. `sparse_checkout_trees`: forward (file->dir & dir->file, with an
    //     empty subdirectory inside `d2f`) and backward (reversing both!).
    fs::create_dir_all(repo_dir.join("d2f/empty_sub/deep_empty")).unwrap();
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    sparse_checkout_trees(&opened, ours_tree, theirs_tree).unwrap();
    assert!(repo_dir.join("f2d").is_dir());
    assert_eq!(
        fs::read_to_string(repo_dir.join("f2d/bar")).unwrap(),
        "now-in-dir\n"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("f2d/sub/leaf")).unwrap(),
        "deep-leaf\n"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("nested/item/deep/leaf.txt")).unwrap(),
        "nested-dir\n"
    );
    assert!(
        fs::symlink_metadata(repo_dir.join("d2f"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("d2f")).unwrap(),
        "now-a-file\n"
    );
    assert_eq!(
        fs::read_to_string(outside.join("keep.txt")).unwrap(),
        "outside-untouched\n"
    );

    // Reverse checkout back to `ours_tree` (exercises both directions again).
    sparse_checkout_trees(&opened, theirs_tree, ours_tree).unwrap();
    assert!(
        fs::symlink_metadata(repo_dir.join("f2d"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("f2d")).unwrap(),
        "was-a-file\n"
    );
    assert!(
        fs::symlink_metadata(repo_dir.join("nested/item"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert!(repo_dir.join("d2f").is_dir());
    assert_eq!(
        fs::read_to_string(repo_dir.join("d2f/bar")).unwrap(),
        "dir-bar\n"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("d2f/sub/baz")).unwrap(),
        "dir-baz\n"
    );
    assert!(
        fs::symlink_metadata(repo_dir.join("d2f/link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(run_git(&repo_dir, &["status", "--porcelain"]).trim(), "");

    // 1b. `merge_clean_into_index` cleanly performs both transitions and merges
    //     `shared.txt`.
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    merge_clean_into_index(&opened, theirs_id).unwrap();
    assert!(repo_dir.join("f2d").is_dir());
    assert_eq!(
        fs::read_to_string(repo_dir.join("f2d/bar")).unwrap(),
        "now-in-dir\n"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("f2d/sub/leaf")).unwrap(),
        "deep-leaf\n"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("nested/item/deep/leaf.txt")).unwrap(),
        "nested-dir\n"
    );
    assert!(
        fs::symlink_metadata(repo_dir.join("d2f"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("d2f")).unwrap(),
        "now-a-file\n"
    );
    assert_eq!(
        fs::read_to_string(repo_dir.join("shared.txt")).unwrap(),
        "ours\ntwo\nthree\nfour\ntheirs\n"
    );
    assert_eq!(
        fs::read_to_string(outside.join("keep.txt")).unwrap(),
        "outside-untouched\n"
    );
    // Worktree matches merged index cleanly (only staged diffs against HEAD).
    assert_eq!(run_git(&repo_dir, &["diff"]).trim(), "");
    assert!(base_tree != theirs_tree);

    // 2. Sparse-checkout enabled: file->dir where target is omitted and dir->file
    //    where target is omitted.
    let sparse_dir = tmp.path().join("sparse-transitions");
    fs::create_dir(&sparse_dir).unwrap();
    run_git(&sparse_dir, &["init", "-b", "main"]);
    fs::write(sparse_dir.join("keep.txt"), "keep\n").unwrap();
    fs::write(sparse_dir.join("f2d"), "file\n").unwrap();
    fs::create_dir_all(sparse_dir.join("d2f")).unwrap();
    fs::write(sparse_dir.join("d2f/bar"), "bar\n").unwrap();
    run_git(&sparse_dir, &["add", "-A"]);
    run_git(&sparse_dir, &["commit", "-m", "base"]);
    let sparse_base_tree = open_fail_closed(&sparse_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&sparse_dir, &["checkout", "-b", "next"]);
    fs::remove_file(sparse_dir.join("f2d")).unwrap();
    fs::create_dir_all(sparse_dir.join("f2d")).unwrap();
    fs::write(sparse_dir.join("f2d/bar"), "new-bar\n").unwrap();
    fs::remove_dir_all(sparse_dir.join("d2f")).unwrap();
    fs::write(sparse_dir.join("d2f"), "new-file\n").unwrap();
    run_git(&sparse_dir, &["add", "-A"]);
    run_git(&sparse_dir, &["commit", "-m", "next"]);
    let sparse_next_tree = open_fail_closed(&sparse_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&sparse_dir, &["checkout", "main"]);
    run_git(&sparse_dir, &["config", "core.sparseCheckout", "true"]);
    fs::create_dir_all(sparse_dir.join(".git/info")).unwrap();
    fs::write(
        sparse_dir.join(".git/info/sparse-checkout"),
        "/keep.txt\n!/f2d/\n!/d2f\n",
    )
    .unwrap();
    let sparse_opened = open_fail_closed(&sparse_dir, &env, &OpenHooks::default()).unwrap();
    sparse_checkout_trees(&sparse_opened, sparse_base_tree, sparse_next_tree).unwrap();
    assert!(!sparse_dir.join("f2d").exists());
    assert!(!sparse_dir.join("d2f").exists());
    assert_eq!(
        fs::read_to_string(sparse_dir.join("keep.txt")).unwrap(),
        "keep\n"
    );
}

#[test]
fn sparse_checkout_and_merge_reject_dirty_file_directory_transitions() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env(tmp.path());
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "outside-secret\n").unwrap();

    // --- A. Directory-to-file negative cases ---
    let d2f_repo = tmp.path().join("d2f-dirty");
    fs::create_dir(&d2f_repo).unwrap();
    run_git(&d2f_repo, &["init", "-b", "main"]);
    fs::write(d2f_repo.join(".gitignore"), "*.ignored\n").unwrap();
    fs::create_dir_all(d2f_repo.join("foo/sub")).unwrap();
    fs::write(d2f_repo.join("foo/bar"), "tracked-bar\n").unwrap();
    fs::write(d2f_repo.join("foo/sub/baz"), "tracked-baz\n").unwrap();
    run_git(&d2f_repo, &["add", "-A"]);
    run_git(&d2f_repo, &["commit", "-m", "base dir"]);

    run_git(&d2f_repo, &["checkout", "-b", "to-file"]);
    fs::remove_dir_all(d2f_repo.join("foo")).unwrap();
    fs::write(d2f_repo.join("foo"), "replacement-file\n").unwrap();
    run_git(&d2f_repo, &["add", "-A"]);
    run_git(&d2f_repo, &["commit", "-m", "replace dir with file"]);
    let to_file_id =
        gix::ObjectId::from_hex(run_git(&d2f_repo, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    let to_file_tree = open_fail_closed(&d2f_repo, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&d2f_repo, &["checkout", "main"]);
    fs::write(d2f_repo.join("unrelated.txt"), "ours\n").unwrap();
    run_git(&d2f_repo, &["add", "unrelated.txt"]);
    run_git(&d2f_repo, &["commit", "-m", "ours"]);
    let d2f_opened = open_fail_closed(&d2f_repo, &env, &OpenHooks::default()).unwrap();
    let d2f_ours_tree = d2f_opened
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let idx_before = fs::read(d2f_opened.git_dir.join("index")).unwrap();

    // 1. Untracked file inside replaced directory -> DirtyWorktree.
    fs::write(d2f_repo.join("foo/sub/untracked.txt"), "keep-me\n").unwrap();
    let err = sparse_checkout_trees(&d2f_opened, d2f_ours_tree, to_file_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for untracked file inside replaced dir, got: {err:?}"
    );
    let merge_err = merge_clean_into_index(&d2f_opened, to_file_id).unwrap_err();
    assert!(
        matches!(merge_err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree in merge for untracked file inside replaced dir, got: {merge_err:?}"
    );
    assert!(!d2f_opened.git_dir.join("MERGE_HEAD").exists());
    assert_eq!(
        idx_before,
        fs::read(d2f_opened.git_dir.join("index")).unwrap()
    );
    assert_eq!(
        fs::read_to_string(d2f_repo.join("foo/sub/untracked.txt")).unwrap(),
        "keep-me\n"
    );
    assert_eq!(
        fs::read_to_string(d2f_repo.join("foo/bar")).unwrap(),
        "tracked-bar\n"
    );
    fs::remove_file(d2f_repo.join("foo/sub/untracked.txt")).unwrap();

    // 2. Ignored file inside replaced directory -> DirtyWorktree.
    fs::write(d2f_repo.join("foo/build.ignored"), "ignored-data\n").unwrap();
    let err = sparse_checkout_trees(&d2f_opened, d2f_ours_tree, to_file_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for ignored file inside replaced dir, got: {err:?}"
    );
    let merge_err = merge_clean_into_index(&d2f_opened, to_file_id).unwrap_err();
    assert!(
        matches!(merge_err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree in merge for ignored file inside replaced dir, got: {merge_err:?}"
    );
    fs::remove_file(d2f_repo.join("foo/build.ignored")).unwrap();

    // 3. Untracked symlink inside replaced directory -> DirtyWorktree without
    //    traversing or modifying outside directory.
    symlink(&outside, d2f_repo.join("foo/untracked_link")).unwrap();
    let err = sparse_checkout_trees(&d2f_opened, d2f_ours_tree, to_file_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for untracked symlink inside replaced dir, got: {err:?}"
    );
    assert_eq!(
        fs::read_to_string(outside.join("secret.txt")).unwrap(),
        "outside-secret\n"
    );
    fs::remove_file(d2f_repo.join("foo/untracked_link")).unwrap();

    // 4. Dirty tracked file inside replaced directory -> DirtyWorktree.
    fs::write(d2f_repo.join("foo/bar"), "modified-bar\n").unwrap();
    let err = sparse_checkout_trees(&d2f_opened, d2f_ours_tree, to_file_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for dirty tracked file inside replaced dir, got: {err:?}"
    );
    let merge_err = merge_clean_into_index(&d2f_opened, to_file_id).unwrap_err();
    assert!(
        matches!(merge_err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree in merge for dirty tracked file inside replaced dir, got: {merge_err:?}"
    );

    // --- B. File-to-directory negative cases ---
    let f2d_repo = tmp.path().join("f2d-dirty");
    fs::create_dir(&f2d_repo).unwrap();
    run_git(&f2d_repo, &["init", "-b", "main"]);
    fs::write(f2d_repo.join("foo"), "tracked-file\n").unwrap();
    run_git(&f2d_repo, &["add", "foo"]);
    run_git(&f2d_repo, &["commit", "-m", "base file"]);

    run_git(&f2d_repo, &["checkout", "-b", "to-dir"]);
    fs::remove_file(f2d_repo.join("foo")).unwrap();
    fs::create_dir(f2d_repo.join("foo")).unwrap();
    fs::write(f2d_repo.join("foo/bar"), "in-dir\n").unwrap();
    fs::create_dir(f2d_repo.join("untracked_blocker")).unwrap();
    fs::write(f2d_repo.join("untracked_blocker/child"), "child\n").unwrap();
    run_git(&f2d_repo, &["add", "-A"]);
    run_git(&f2d_repo, &["commit", "-m", "replace file with dir"]);
    let to_dir_id =
        gix::ObjectId::from_hex(run_git(&f2d_repo, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    let to_dir_tree = open_fail_closed(&f2d_repo, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    run_git(&f2d_repo, &["checkout", "main"]);
    fs::write(f2d_repo.join("unrelated.txt"), "ours\n").unwrap();
    run_git(&f2d_repo, &["add", "unrelated.txt"]);
    run_git(&f2d_repo, &["commit", "-m", "ours"]);
    let f2d_opened = open_fail_closed(&f2d_repo, &env, &OpenHooks::default()).unwrap();
    let f2d_ours_tree = f2d_opened
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // 1. Dirty tracked file being replaced by a directory -> DirtyWorktree.
    fs::write(f2d_repo.join("foo"), "dirty-file\n").unwrap();
    let err = sparse_checkout_trees(&f2d_opened, f2d_ours_tree, to_dir_tree).unwrap_err();
    assert!(
        matches!(err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree for dirty tracked file in file->dir transition, got: {err:?}"
    );
    let merge_err = merge_clean_into_index(&f2d_opened, to_dir_id).unwrap_err();
    assert!(
        matches!(merge_err, SparseMergeError::DirtyWorktree(_)),
        "expected DirtyWorktree in merge for dirty tracked file in file->dir transition, got: {merge_err:?}"
    );
    assert!(!f2d_opened.git_dir.join("MERGE_HEAD").exists());
    fs::write(f2d_repo.join("foo"), "tracked-file\n").unwrap();

    // 2. Untracked regular file blocking a newly added directory -> rejected without
    //    overwriting the untracked file.
    fs::write(f2d_repo.join("untracked_blocker"), "do-not-overwrite\n").unwrap();
    let err = sparse_checkout_trees(&f2d_opened, f2d_ours_tree, to_dir_tree).unwrap_err();
    assert!(
        err.to_string().contains("non-directory parent"),
        "expected non-directory parent refusal for untracked blocker, got: {err}"
    );
    assert_eq!(
        fs::read_to_string(f2d_repo.join("untracked_blocker")).unwrap(),
        "do-not-overwrite\n"
    );
}

#[test]
fn core_symlinks_false_worktree_checkout_and_merge_bypass_filters() {
    let tmp = TempDir::new().unwrap();
    let env = clean_env(tmp.path());
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "core.autocrlf", "true"]);
    run_git(&repo_dir, &["config", "core.filemode", "true"]);
    run_git(&repo_dir, &["config", "filter.ext.clean", "false"]);
    run_git(&repo_dir, &["config", "filter.ext.smudge", "false"]);

    // Enable CRLF text conversion globally AND attach working-tree-encoding +
    // external filter attributes specifically to `link*` so that any accidental
    // clean/smudge filtering of symlink target bytes is immediately caught.
    fs::write(
        repo_dir.join(".gitattributes"),
        "* text\nlink* text eol=crlf working-tree-encoding=UTF-16 filter=ext\n",
    )
    .unwrap();
    fs::write(repo_dir.join("note.txt"), "line1\nline2\nline3\nline4\n").unwrap();
    symlink("dir/v1\ntarget", repo_dir.join("link_item")).unwrap();
    run_git(
        &repo_dir,
        &["add", ".gitattributes", "note.txt", "link_item"],
    );
    run_git(&repo_dir, &["commit", "-m", "base"]);

    // Create a branch `theirs` updating the tracked symlink target (also with `\n`)
    // and making a non-conflicting edit to `note.txt`.
    run_git(&repo_dir, &["checkout", "-b", "theirs"]);
    fs::remove_file(repo_dir.join("link_item")).unwrap();
    symlink("dir/v2\ntarget-updated", repo_dir.join("link_item")).unwrap();
    fs::write(
        repo_dir.join("note.txt"),
        "line1\nline2\nline3\ntheirs-line4\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "link_item", "note.txt"]);
    run_git(&repo_dir, &["commit", "-m", "theirs update"]);
    let theirs_commit_id =
        gix::ObjectId::from_hex(run_git(&repo_dir, &["rev-parse", "HEAD"]).trim().as_bytes())
            .unwrap();
    let theirs_tree = open_fail_closed(&repo_dir, &env, &OpenHooks::default())
        .unwrap()
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Advance `main` with a non-conflicting edit to `note.txt`.
    run_git(&repo_dir, &["checkout", "main"]);
    fs::write(
        repo_dir.join("note.txt"),
        "ours-line1\nline2\nline3\nline4\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "note.txt"]);
    run_git(&repo_dir, &["commit", "-m", "ours update"]);

    // Now disable symlinks and re-checkout `main` via Git so the worktree has
    // symlink-as-regular-file materialization on disk.
    run_git(&repo_dir, &["config", "core.symlinks", "false"]);
    fs::remove_file(repo_dir.join("link_item")).unwrap();
    fs::remove_file(repo_dir.join("note.txt")).unwrap();
    run_git(&repo_dir, &["checkout", "--", "link_item", "note.txt"]);
    let initial_meta = fs::symlink_metadata(repo_dir.join("link_item")).unwrap();
    assert!(
        initial_meta.file_type().is_file() && !initial_meta.file_type().is_symlink(),
        "git checkout under core.symlinks=false should materialize a regular file"
    );
    assert_eq!(
        fs::read(repo_dir.join("link_item")).unwrap(),
        b"dir/v1\ntarget"
    );
    assert_eq!(
        fs::read(repo_dir.join("note.txt")).unwrap(),
        b"ours-line1\r\nline2\r\nline3\r\nline4\r\n"
    );

    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let ours_tree = opened
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // 1. `add_attached_worktree` under `core.symlinks = false` materializes the
    //    symlink as a plain regular file with raw target bytes (no CRLF, no UTF-16,
    //    no external filter error), while still applying CRLF to regular text files.
    let wt_attached = tmp.path().join("wt-attached");
    add_attached_worktree(
        &opened,
        &env,
        "wt-attached",
        &wt_attached,
        "refs/heads/theirs",
    )
    .unwrap();
    let wt_attached_link_meta = fs::symlink_metadata(wt_attached.join("link_item")).unwrap();
    assert!(
        wt_attached_link_meta.file_type().is_file()
            && !wt_attached_link_meta.file_type().is_symlink()
    );
    assert_eq!(
        fs::read(wt_attached.join("link_item")).unwrap(),
        b"dir/v2\ntarget-updated"
    );
    assert_eq!(
        fs::read(wt_attached.join("note.txt")).unwrap(),
        b"line1\r\nline2\r\nline3\r\ntheirs-line4\r\n"
    );
    let wt_attached_opened = open_fail_closed(&wt_attached, &env, &OpenHooks::default()).unwrap();
    let wt_attached_index = wt_attached_opened.repo.open_index().unwrap();
    assert_eq!(
        wt_attached_index
            .entry_by_path("link_item".into())
            .expect("link_item index entry")
            .mode,
        gix::index::entry::Mode::SYMLINK
    );
    assert_eq!(
        run_git(&wt_attached, &["status", "--porcelain"]).trim(),
        "",
        "attached worktree materialized under core.symlinks=false must be clean to git"
    );

    // 2. `add_detached_worktree_with_committer` behaves identically under `core.symlinks = false`.
    let wt_detached = tmp.path().join("wt-detached");
    let committer = ActorSignature {
        name: "Tester".to_string(),
        email: "tester@example.invalid".to_string(),
        unix_seconds: 1700000300,
        offset_minutes: 0,
    };
    add_detached_worktree_with_committer(
        &opened,
        &env,
        "wt-detached",
        &wt_detached,
        theirs_commit_id,
        &committer,
        None,
    )
    .unwrap();
    let wt_detached_link_meta = fs::symlink_metadata(wt_detached.join("link_item")).unwrap();
    assert!(
        wt_detached_link_meta.file_type().is_file()
            && !wt_detached_link_meta.file_type().is_symlink()
    );
    assert_eq!(
        fs::read(wt_detached.join("link_item")).unwrap(),
        b"dir/v2\ntarget-updated"
    );
    assert_eq!(
        fs::read(wt_detached.join("note.txt")).unwrap(),
        b"line1\r\nline2\r\nline3\r\ntheirs-line4\r\n"
    );
    assert_eq!(
        run_git(&wt_detached, &["status", "--porcelain"]).trim(),
        "",
        "detached worktree materialized under core.symlinks=false must be clean to git"
    );

    // 3. `sparse_checkout_trees` accepts a clean symlink-as-file (even if +x is set
    //    under `core.filemode = true`) and writes the updated target verbatim without
    //    CRLF/encoding/external filters.
    fs::set_permissions(
        repo_dir.join("link_item"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    sparse_checkout_trees(&opened, ours_tree, theirs_tree).unwrap();
    let checked_out_meta = fs::symlink_metadata(repo_dir.join("link_item")).unwrap();
    assert!(checked_out_meta.file_type().is_file() && !checked_out_meta.file_type().is_symlink());
    assert_eq!(
        fs::read(repo_dir.join("link_item")).unwrap(),
        b"dir/v2\ntarget-updated"
    );
    assert_eq!(
        fs::read(repo_dir.join("note.txt")).unwrap(),
        b"line1\r\nline2\r\nline3\r\ntheirs-line4\r\n"
    );

    // Reverse checkout back to `ours_tree` also succeeds cleanly.
    sparse_checkout_trees(&opened, theirs_tree, ours_tree).unwrap();
    assert!(
        fs::symlink_metadata(repo_dir.join("link_item"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read(repo_dir.join("link_item")).unwrap(),
        b"dir/v1\ntarget"
    );
    assert_eq!(
        run_git(&repo_dir, &["status", "--porcelain"]).trim(),
        "",
        "worktree after sparse_checkout_trees under core.symlinks=false must be clean to git"
    );

    // 4. Dirty symlink-as-file (e.g. LF changed to CRLF) MUST be rejected because
    //    symlink target bytes are hashed raw without clean filters.
    fs::write(repo_dir.join("link_item"), b"dir/v1\r\ntarget").unwrap();
    let dirty_checkout = sparse_checkout_trees(&opened, ours_tree, theirs_tree).unwrap_err();
    assert!(
        matches!(dirty_checkout, SparseMergeError::DirtyWorktree(ref msg) if msg.contains("dirty path")),
        "expected dirty path refusal for CRLF-modified symlink-as-file, got: {dirty_checkout:?}"
    );
    let dirty_merge = merge_clean_into_index(&opened, theirs_commit_id).unwrap_err();
    assert!(
        matches!(dirty_merge, SparseMergeError::DirtyWorktree(ref msg) if msg.contains("dirty path")),
        "expected dirty path refusal in merge for CRLF-modified symlink-as-file, got: {dirty_merge:?}"
    );
    assert!(!opened.git_dir.join("MERGE_HEAD").exists());

    // Restore exact raw symlink bytes and verify `merge_clean_into_index` succeeds cleanly.
    fs::write(repo_dir.join("link_item"), b"dir/v1\ntarget").unwrap();
    merge_clean_into_index(&opened, theirs_commit_id).unwrap();
    let merged_meta = fs::symlink_metadata(repo_dir.join("link_item")).unwrap();
    assert!(merged_meta.file_type().is_file() && !merged_meta.file_type().is_symlink());
    assert_eq!(
        fs::read(repo_dir.join("link_item")).unwrap(),
        b"dir/v2\ntarget-updated"
    );
    assert_eq!(
        fs::read(repo_dir.join("note.txt")).unwrap(),
        b"ours-line1\r\nline2\r\nline3\r\ntheirs-line4\r\n"
    );
    let merged_index = opened.repo.open_index().unwrap();
    assert_eq!(
        merged_index
            .entry_by_path("link_item".into())
            .expect("merged link_item index entry")
            .mode,
        gix::index::entry::Mode::SYMLINK
    );
    assert_eq!(
        run_git(&repo_dir, &["status", "--porcelain"]),
        "M  link_item\nM  note.txt\n",
        "merged worktree under core.symlinks=false must have only staged merge changes"
    );

    // 5. Under `core.symlinks = true`, a regular file at a tracked symlink path
    //    is still rejected as a changed file type even when its bytes match.
    run_git(&repo_dir, &["merge", "--abort"]);
    run_git(&repo_dir, &["config", "core.symlinks", "true"]);
    let opened_symlinks_on = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    // Ensure `link_item` is still a regular file with exact target bytes.
    assert!(
        fs::symlink_metadata(repo_dir.join("link_item"))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read(repo_dir.join("link_item")).unwrap(),
        b"dir/v1\ntarget"
    );
    let type_err = sparse_checkout_trees(&opened_symlinks_on, ours_tree, theirs_tree).unwrap_err();
    assert!(
        matches!(type_err, SparseMergeError::DirtyWorktree(ref msg) if msg.contains("changed file type")),
        "expected changed file type refusal when core.symlinks=true, got: {type_err:?}"
    );
}

#[test]
fn status_and_index_audit_detects_unreadable_tracked_symlink_under_core_symlinks_false() {
    if is_root() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Tester"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "tester@example.invalid"],
    );

    fs::write(repo_dir.join("target.txt"), "hello\n").unwrap();
    symlink("target.txt", repo_dir.join("link_item")).unwrap();
    run_git(&repo_dir, &["add", "target.txt", "link_item"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    // Disable symlinks and re-checkout `link_item` so Git materializes the
    // tracked symlink as a regular file on disk while keeping `Mode::SYMLINK`
    // in the index.
    run_git(&repo_dir, &["config", "core.symlinks", "false"]);
    fs::remove_file(repo_dir.join("link_item")).unwrap();
    run_git(&repo_dir, &["checkout", "--", "link_item"]);

    let link_path = repo_dir.join("link_item");
    let link_meta = fs::symlink_metadata(&link_path).unwrap();
    assert!(
        link_meta.file_type().is_file() && !link_meta.file_type().is_symlink(),
        "expected regular file materialization under core.symlinks=false"
    );

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let idx = opened.repo.open_index().unwrap();
    assert_eq!(
        idx.entry_by_path("link_item".into())
            .expect("tracked symlink index entry")
            .mode,
        gix::index::entry::Mode::SYMLINK
    );

    // Clean baseline before chmod 000.
    let (clean, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert!(clean.is_empty(), "expected clean status, got: {clean:?}");

    // chmod 000 on the materialized symlink regular file must emit
    // STATUS_WT_UNREADABLE instead of letting gix-status abort on PermissionDenied.
    fs::set_permissions(&link_path, fs::Permissions::from_mode(0o000)).unwrap();

    let (full, _) = status_and_index_audit(&opened, false, None).unwrap();
    assert_eq!(full.len(), 1, "got: {full:?}");
    assert_eq!(full[0].path, "link_item");
    assert_ne!(full[0].status & STATUS_WT_UNREADABLE, 0);

    let (scoped, _) = status_and_index_audit(&opened, false, Some(&["link_item"])).unwrap();
    assert_eq!(scoped.len(), 1, "got: {scoped:?}");
    assert_eq!(scoped[0].path, "link_item");
    assert_ne!(scoped[0].status & STATUS_WT_UNREADABLE, 0);

    let (unrelated, _) = status_and_index_audit(&opened, false, Some(&["target.txt"])).unwrap();
    assert!(
        unrelated.is_empty(),
        "expected unrelated path clean, got: {unrelated:?}"
    );

    // Also verify with core.trustctime=false.
    run_git(&repo_dir, &["config", "core.trustctime", "false"]);
    let opened_no_ctime = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let (full_no_ctime, _) = status_and_index_audit(&opened_no_ctime, false, None).unwrap();
    assert_eq!(full_no_ctime.len(), 1, "got: {full_no_ctime:?}");
    assert_eq!(full_no_ctime[0].path, "link_item");
    assert_ne!(full_no_ctime[0].status & STATUS_WT_UNREADABLE, 0);

    // Restore permissions so TempDir cleans up cleanly.
    fs::set_permissions(&link_path, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn status_and_index_audit_refuses_uncommitted_gitattributes_clean_filter() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo(&tmp);
    let marker = tmp.path().join("filter-ran");
    run_git(
        &repo_dir,
        &[
            "config",
            "filter.trap.clean",
            &format!("touch {}", marker.display()),
        ],
    );
    fs::write(repo_dir.join(".gitattributes"), "README.md filter=trap\n").unwrap();
    fs::write(repo_dir.join("README.md"), "dirty-content\n").unwrap();

    let env = clean_env(tmp.path());
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    let status_err = status_and_index_audit(&opened, false, None).unwrap_err();
    assert!(
        status_err.contains("external filter"),
        "expected external filter refusal for uncommitted .gitattributes, got: {status_err}"
    );
    assert!(!marker.exists(), "external clean filter executed!");
}

#[test]
fn xdg_git_config_supplies_branch_signature_identity() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    // Do NOT configure local user.name/user.email so identity resolves from XDG config.
    run_git(&repo_dir, &["init", "-b", "main"]);
    fs::write(repo_dir.join("base.txt"), "base\n").unwrap();
    run_git(&repo_dir, &["add", "base.txt"]);
    run_git(&repo_dir, &["commit", "-m", "base"]);

    let xdg_home = tmp.path().join("fake-home");
    fs::create_dir_all(xdg_home.join(".config/git")).unwrap();
    fs::write(
        xdg_home.join(".config/git/config"),
        "[user]\n\tname = XDG User\n\temail = xdg@example.invalid\n",
    )
    .unwrap();
    let xdg_env = DiscoveryEnv {
        home: Some(xdg_home),
        git_config_nosystem: true,
        ..Default::default()
    };
    let xdg_open = open_fail_closed(&repo_dir, &xdg_env, &OpenHooks::default()).unwrap();
    let resolved = branch_signatures(
        &xdg_open,
        &xdg_env,
        "refs/heads/tasks",
        &SignatureEnv {
            fallback_unix_secs: 1_700_000_000,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(resolved.author.name, "XDG User");
    assert_eq!(resolved.author.email, "xdg@example.invalid");
}
