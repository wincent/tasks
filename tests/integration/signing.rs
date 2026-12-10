use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use crate::common::is_root;
use crate::fixtures::{generate_ssh_ed25519_keypair, write_executable};
use tasks::discovery::{ConfigRecord, ConfigScope};
use tasks::signing::{parse_signing_policy, sign_payload, verify_merge_signature};
use tasks::worktrees::ActorSignature;
use tempfile::TempDir;

#[test]
fn ssh_verify_time_uses_utc_z_and_revocation_fails_closed() {
    let tmp = TempDir::new().unwrap();
    let args_log = tmp.path().join("ssh-args.log");
    let mode_log = tmp.path().join("sig-modes.log");
    let fake_ssh = tmp.path().join("fake-ssh-keygen.sh");
    write_executable(
        &fake_ssh,
        &format!(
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
    write_executable(
        &fake_ssh,
        &format!(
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
