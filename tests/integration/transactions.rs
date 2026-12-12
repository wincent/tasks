use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use crate::fixtures::{
    clean_env_minimal, commit_files, init_git_repo, is_case_insensitive_fs, open_default, run_git,
    run_git_stdin, tasks_cmd,
};
use gix::prelude::Write as ObjWrite;
use tasks::discovery::OpenedRepository;
use tasks::history::tree_changes;
use tasks::inspect::reference_exact;
use tasks::transactions::{
    RefTransaction, RefTxError, SignatureEnv, TreeEdit, branch_signatures, commit_buffer,
    edit_tree, extract_commit_signature, local_offset_minutes, resolve_signatures_from_records,
    validate_index_format_bytes, write_signed_commit,
};
use tasks::worktrees::ActorSignature;
use tempfile::TempDir;

#[test]
fn ref_transaction_cas_lock_guards_and_delete() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "c1");
    let c2 = commit_files(&repo_dir, &[("a.txt", "2\n")], "c2");
    let opened = open_default(&repo_dir);
    let actor = ActorSignature {
        name: "Publisher".into(),
        email: "pub@example.invalid".into(),
        unix_seconds: 1700000100,
        offset_minutes: 0,
    };

    // 1. Create new branch with guard on `refs/heads/main`!
    let mut exp = BTreeMap::new();
    exp.insert("refs/heads/main".to_string(), Some(c2));
    exp.insert("refs/heads/topic".to_string(), None);
    let tx = RefTransaction::prepare(
        &opened,
        Some("refs/heads/topic"),
        Some(c1),
        &exp,
        Some(actor.clone()),
        "create topic",
    )
    .unwrap();
    // While tx is held, a concurrent lock on `refs/heads/main` MUST fail!
    let mut main_only = BTreeMap::new();
    main_only.insert("refs/heads/main".to_string(), Some(c2));
    assert!(RefTransaction::lock_refs(&opened, &main_only).is_err());

    tx.commit().unwrap();
    assert_eq!(
        reference_exact(&opened, "refs/heads/topic").unwrap().id,
        Some(c1)
    );

    // 2. CAS mismatch -> RefTxError::Changed!
    let mut wrong = BTreeMap::new();
    wrong.insert("refs/heads/topic".to_string(), Some(c2));
    let err = RefTransaction::prepare(
        &opened,
        Some("refs/heads/topic"),
        Some(c2),
        &wrong,
        Some(actor.clone()),
        "stale",
    )
    .err()
    .unwrap();
    assert!(matches!(err, RefTxError::Changed { .. }), "got: {err}");

    // 3. Delete ref atomically!
    let mut del_exp = BTreeMap::new();
    del_exp.insert("refs/heads/topic".to_string(), Some(c1));
    let tx_del = RefTransaction::prepare(
        &opened,
        Some("refs/heads/topic"),
        None,
        &del_exp,
        Some(actor),
        "delete topic",
    )
    .unwrap();
    tx_del.commit().unwrap();
    assert!(reference_exact(&opened, "refs/heads/topic").is_err());
}

#[test]
fn ref_transaction_prepared_lock_continuity_and_abort() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "c1");
    let c2 = commit_files(&repo_dir, &[("a.txt", "2\n")], "c2");
    run_git(&repo_dir, &["branch", "topic", &c1.to_string()]);
    run_git(&repo_dir, &["branch", "lower/a", &c1.to_string()]);

    let opened = open_default(&repo_dir);
    let actor = ActorSignature {
        name: "Publisher".into(),
        email: "pub@example.invalid".into(),
        unix_seconds: 1700000100,
        offset_minutes: 0,
    };

    // 1. Prepared lock continuity: gix-ref's transaction holds `topic.lock` with
    //    the new OID already written from `prepare()` through `commit()` (same inode!).
    let mut exp = BTreeMap::new();
    exp.insert("refs/heads/main".to_string(), Some(c2));
    exp.insert("refs/heads/topic".to_string(), Some(c1));
    let tx = RefTransaction::prepare(
        &opened,
        Some("refs/heads/topic"),
        Some(c2),
        &exp,
        Some(actor.clone()),
        "advance topic",
    )
    .unwrap();

    let topic_lock = opened.common_dir.join("refs/heads/topic.lock");
    let topic_ref = opened.common_dir.join("refs/heads/topic");
    assert_eq!(
        fs::read_to_string(&topic_lock).unwrap(),
        format!("{c2}\n"),
        "target lock must already be prepared by gix-ref before commit()"
    );
    let lock_ino = fs::symlink_metadata(&topic_lock).unwrap().ino();

    // Concurrent prepare on target_ref and lock_refs on guard ref must both fail immediately
    // with `RefTxError::Locked` identifying the contended ref.
    let mut topic_only = BTreeMap::new();
    topic_only.insert("refs/heads/topic".to_string(), Some(c1));
    let target_err = RefTransaction::prepare(
        &opened,
        Some("refs/heads/topic"),
        Some(c2),
        &topic_only,
        Some(actor.clone()),
        "race",
    )
    .err()
    .unwrap();
    assert!(
        matches!(
            &target_err,
            RefTxError::Locked { name, .. } if name == "refs/heads/topic"
        ),
        "expected RefTxError::Locked for target_ref, got: {target_err:?}"
    );
    let mut main_only = BTreeMap::new();
    main_only.insert("refs/heads/main".to_string(), Some(c2));
    let guard_err = RefTransaction::lock_refs(&opened, &main_only)
        .err()
        .unwrap();
    assert!(
        matches!(
            &guard_err,
            RefTxError::Locked { name, .. } if name == "refs/heads/main"
        ),
        "expected RefTxError::Locked for guard ref, got: {guard_err:?}"
    );

    tx.commit().unwrap();
    assert!(!topic_lock.exists());
    assert_eq!(
        fs::symlink_metadata(&topic_ref).unwrap().ino(),
        lock_ino,
        "commit() must atomically rename the same lockfile prepared in prepare() with no unlock-relock gap"
    );
    assert_eq!(
        reference_exact(&opened, "refs/heads/topic").unwrap().id,
        Some(c2)
    );

    // 2. Dropping a prepared transaction rolls back cleanly without modifying the ref.
    let mut back_exp = BTreeMap::new();
    back_exp.insert("refs/heads/topic".to_string(), Some(c2));
    {
        let tx_abort = RefTransaction::prepare(
            &opened,
            Some("refs/heads/topic"),
            Some(c1),
            &back_exp,
            Some(actor.clone()),
            "will abort",
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&topic_lock).unwrap(), format!("{c1}\n"));
        drop(tx_abort);
    }
    assert!(!topic_lock.exists());
    assert_eq!(
        reference_exact(&opened, "refs/heads/topic").unwrap().id,
        Some(c2)
    );
}

struct RefTxFixture {
    repo_dir: PathBuf,
    opened: OpenedRepository,
    c1: gix::ObjectId,
    c2: gix::ObjectId,
    actor: ActorSignature,
}

fn init_ref_tx_fixture(tmp: &TempDir) -> RefTxFixture {
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "c1");
    let c2 = commit_files(&repo_dir, &[("a.txt", "2\n")], "c2");
    run_git(&repo_dir, &["branch", "topic", &c2.to_string()]);
    run_git(&repo_dir, &["branch", "lower/a", &c1.to_string()]);

    let opened = open_default(&repo_dir);
    let actor = ActorSignature {
        name: "Publisher".into(),
        email: "pub@example.invalid".into(),
        unix_seconds: 1_700_000_100,
        offset_minutes: 0,
    };
    RefTxFixture {
        repo_dir,
        opened,
        c1,
        c2,
        actor,
    }
}

#[test]
fn ref_transaction_does_not_create_dirs_on_validation_or_cas_failure() {
    let tmp = TempDir::new().unwrap();
    let fx = init_ref_tx_fixture(&tmp);

    // No `fs::create_dir_all` before validation succeeds, and CAS failure cleans up empty dirs.
    let mut bad_del = BTreeMap::new();
    bad_del.insert("refs/heads/no-dir-1/sub".to_string(), None);
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/no-dir-1/sub"),
            None,
            &bad_del,
            Some(fx.actor.clone()),
            "invalid delete"
        ),
        Err(RefTxError::Other(_))
    ));
    assert!(!fx.opened.common_dir.join("refs/heads/no-dir-1").exists());

    let bogus_oid = gix::ObjectId::from_hex(b"deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").unwrap();
    let mut bad_oid = BTreeMap::new();
    bad_oid.insert("refs/heads/no-dir-2/sub".to_string(), None);
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/no-dir-2/sub"),
            Some(bogus_oid),
            &bad_oid,
            Some(fx.actor.clone()),
            "missing commit"
        ),
        Err(RefTxError::Other(_))
    ));
    assert!(!fx.opened.common_dir.join("refs/heads/no-dir-2").exists());

    let bad_actor = ActorSignature {
        name: "Bad <Name>".into(),
        email: "bad@example.invalid".into(),
        unix_seconds: 1_700_000_100,
        offset_minutes: 0,
    };
    let mut bad_committer = BTreeMap::new();
    bad_committer.insert("refs/heads/no-dir-3/sub".to_string(), None);
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/no-dir-3/sub"),
            Some(fx.c1),
            &bad_committer,
            Some(bad_actor),
            "bad actor"
        ),
        Err(RefTxError::Other(_))
    ));
    assert!(!fx.opened.common_dir.join("refs/heads/no-dir-3").exists());

    let mut absent_cas = BTreeMap::new();
    absent_cas.insert("refs/heads/no-dir-4/sub".to_string(), Some(fx.c1));
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/no-dir-4/sub"),
            Some(fx.c2),
            &absent_cas,
            Some(fx.actor),
            "absent cas"
        ),
        Err(RefTxError::Changed { .. })
    ));
    assert!(!fx.opened.common_dir.join("refs/heads/no-dir-4").exists());
}

#[test]
fn ref_transaction_maps_precommit_cas_mismatches_to_changed() {
    let tmp = TempDir::new().unwrap();
    let fx = init_ref_tx_fixture(&tmp);

    // Pre-commit CAS failures map to `RefTxError::Changed` (never `Publication`).
    // Includes `expected = None` when ref exists with different OID AND with same OID,
    // stale delete, absent delete, and symbolic HEAD.
    let mut exists_diff = BTreeMap::new();
    exists_diff.insert("refs/heads/topic".to_string(), None);
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/topic"),
            Some(fx.c1),
            &exists_diff,
            Some(fx.actor.clone()),
            "already exists diff"
        ),
        Err(RefTxError::Changed { .. })
    ));
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/topic"),
            Some(fx.c2),
            &exists_diff,
            Some(fx.actor.clone()),
            "already exists same oid"
        ),
        Err(RefTxError::Changed { .. })
    ));
    let mut stale_del = BTreeMap::new();
    stale_del.insert("refs/heads/topic".to_string(), Some(fx.c1));
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/topic"),
            None,
            &stale_del,
            Some(fx.actor.clone()),
            "stale delete"
        ),
        Err(RefTxError::Changed { .. })
    ));
    let mut absent_del = BTreeMap::new();
    absent_del.insert("refs/heads/does-not-exist".to_string(), Some(fx.c1));
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/does-not-exist"),
            None,
            &absent_del,
            Some(fx.actor.clone()),
            "absent delete"
        ),
        Err(RefTxError::Changed { .. })
    ));
    let mut sym_head = BTreeMap::new();
    sym_head.insert("HEAD".to_string(), Some(fx.c2));
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("HEAD"),
            Some(fx.c1),
            &sym_head,
            Some(fx.actor),
            "symbolic head"
        ),
        Err(RefTxError::Changed { .. })
    ));
}

#[test]
fn ref_transaction_enforces_exact_case_on_loose_and_packed_refs() {
    let tmp = TempDir::new().unwrap();
    let fx = init_ref_tx_fixture(&tmp);

    // Exact-case verification on case-insensitive filesystems (APFS) and packed-refs.
    let mut wrong_case = BTreeMap::new();
    wrong_case.insert("refs/heads/Main".to_string(), Some(fx.c2));
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/Main"),
            Some(fx.c1),
            &wrong_case,
            Some(fx.actor.clone()),
            "wrong case update"
        ),
        Err(RefTxError::Changed { .. })
    ));
    assert!(matches!(
        RefTransaction::prepare(
            &fx.opened,
            Some("refs/heads/Main"),
            None,
            &wrong_case,
            Some(fx.actor.clone()),
            "wrong case delete"
        ),
        Err(RefTxError::Changed { .. })
    ));
    assert!(matches!(
        RefTransaction::lock_refs(&fx.opened, &wrong_case),
        Err(RefTxError::Changed { .. })
    ));
    assert_eq!(
        reference_exact(&fx.opened, "refs/heads/main").unwrap().id,
        Some(fx.c2),
        "refs/heads/main must remain untouched after wrong-case attempts"
    );

    // If filesystem is case-insensitive (e.g. macOS APFS), creating `refs/heads/Lower/b`
    // under existing directory `refs/heads/lower` must also fail closed.
    let fs_case_insensitive = is_case_insensitive_fs(&fx.opened.common_dir);
    if fs_case_insensitive {
        let mut wrong_dir_case = BTreeMap::new();
        wrong_dir_case.insert("refs/heads/Lower/b".to_string(), None);
        assert!(matches!(
            RefTransaction::prepare(
                &fx.opened,
                Some("refs/heads/Lower/b"),
                Some(fx.c2),
                &wrong_dir_case,
                Some(fx.actor.clone()),
                "wrong parent dir case"
            ),
            Err(RefTxError::Changed { .. })
        ));
        assert!(!fx.opened.common_dir.join("refs/heads/lower/b").exists());
    }

    // Packed-refs exact-case check.
    run_git(&fx.repo_dir, &["pack-refs", "--all"]);
    let opened_packed = open_default(&fx.repo_dir);
    assert!(matches!(
        RefTransaction::prepare(
            &opened_packed,
            Some("refs/heads/Main"),
            Some(fx.c1),
            &wrong_case,
            Some(fx.actor),
            "wrong case packed"
        ),
        Err(RefTxError::Changed { .. })
    ));
}

#[test]
fn signatures_branch_context_and_commit_signing_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "init");

    let br_cfg = tmp.path().join("branch-id.cfg");
    fs::write(
        &br_cfg,
        "[user]\nname = Branch Bot\nemail = bot@example.invalid\n",
    )
    .unwrap();
    run_git(&repo_dir, &["config", "user.name", "Main User"]);
    run_git(&repo_dir, &["config", "user.email", "main@example.invalid"]);
    run_git(
        &repo_dir,
        &[
            "config",
            "includeIf.onbranch:tasks.path",
            br_cfg.to_str().unwrap(),
        ],
    );

    let opened = open_default(&repo_dir);
    let sig_env = SignatureEnv {
        fallback_unix_secs: 1700000500,
        ..Default::default()
    };
    let main_sigs = resolve_signatures_from_records(&opened.effective_records, &sig_env).unwrap();
    assert_eq!(main_sigs.author.name, "Main User");
    let tasks_sigs =
        branch_signatures(&opened, &clean_env_minimal(), "refs/heads/tasks", &sig_env).unwrap();
    assert_eq!(tasks_sigs.author.name, "Branch Bot");
    assert_eq!(tasks_sigs.committer.email, "bot@example.invalid");

    // Signed commit buffer -> write_signed_commit -> extract_commit_signature -> git fsck!
    let tree_id = opened
        .repo
        .find_commit(c1)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let payload = commit_buffer(
        &opened,
        tree_id,
        &[c1],
        &tasks_sigs.author,
        &tasks_sigs.committer,
        "signed metadata commit\n",
    )
    .unwrap();
    let fake_sig =
        b"-----BEGIN PGP SIGNATURE-----\nVersion: Test\n\nabcd1234\n-----END PGP SIGNATURE-----\n";
    assert!(write_signed_commit(&opened, &payload, b"").is_err());
    let signed_id = write_signed_commit(&opened, &payload, fake_sig).unwrap();
    let (got_sig, got_payload) = extract_commit_signature(&opened, signed_id).unwrap();
    assert_eq!(got_sig, fake_sig);
    assert_eq!(got_payload, payload);
    // Unsigned commit returns error
    assert!(extract_commit_signature(&opened, c1).is_err());
    // Real `git fsck` accepts the signed commit object we wrote!
    run_git(
        &repo_dir,
        &[
            "update-ref",
            "refs/heads/signed-check",
            &signed_id.to_string(),
        ],
    );
    run_git(&repo_dir, &["fsck", "--strict"]);
}

#[test]
fn raw_gpgsig_byte_fidelity_negative_zero_header_order_and_extra_headers() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "base");
    let opened = open_default(&repo_dir);
    let tree_id = opened
        .repo
        .find_commit(c1)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Raw unsigned commit payload with `-0000` timestamps, extra headers BEFORE
    // and AFTER `encoding`, multi-line extra header, and a fake `gpgsig` in body.
    let raw_payload = format!(
        concat!(
            "tree {tree_id}\n",
            "parent {c1}\n",
            "author Raw Author <raw@example.invalid> 1700000000 -0000\n",
            "committer Raw Committer <raw@example.invalid> 1700000000 -0000\n",
            "x-before first line\n",
            " second line\n",
            "encoding ISO-8859-1\n",
            "x-after trailing extra\n",
            "\n",
            "Subject line\n",
            "\n",
            "gpgsig FAKE-IN-BODY\n",
            "Body trailing text\n",
        ),
        tree_id = tree_id,
        c1 = c1,
    )
    .into_bytes();

    let sig =
        b"-----BEGIN PGP SIGNATURE-----\nVersion: Test\n\n  indented\nabcd1234\n-----END PGP SIGNATURE-----\n";
    let signed_id = write_signed_commit(&opened, &raw_payload, sig).unwrap();

    // Verify raw commit bytes in ODB preserve `-0000`, header ordering, and extra headers verbatim.
    let raw_obj = opened.repo.find_object(signed_id).unwrap();
    let raw_text = String::from_utf8(raw_obj.data.clone()).unwrap();
    assert!(
        raw_text.contains("1700000000 -0000\n"),
        "must preserve -0000 verbatim, got:\n{raw_text}"
    );
    let idx_before = raw_text
        .find("x-before first line\n second line\n")
        .unwrap();
    let idx_encoding = raw_text.find("encoding ISO-8859-1\n").unwrap();
    let idx_after = raw_text.find("x-after trailing extra\n").unwrap();
    let idx_gpgsig = raw_text
        .find("gpgsig -----BEGIN PGP SIGNATURE-----\n")
        .unwrap();
    let idx_sep = raw_text.find("\n\nSubject line\n").unwrap();
    assert!(idx_before < idx_encoding && idx_encoding < idx_after && idx_after < idx_gpgsig);
    assert!(idx_gpgsig < idx_sep);

    // Round-trip extract_commit_signature restores both signature and payload byte-for-byte.
    let (got_sig, got_payload) = extract_commit_signature(&opened, signed_id).unwrap();
    assert_eq!(got_sig, sig);
    assert_eq!(got_payload, raw_payload);

    // Real `git fsck --strict` accepts our spliced signed commit.
    run_git(
        &repo_dir,
        &[
            "update-ref",
            "refs/heads/raw-signed",
            &signed_id.to_string(),
        ],
    );
    run_git(&repo_dir, &["fsck", "--strict"]);

    // Reject signing a payload that already has a `gpgsig` header.
    assert!(write_signed_commit(&opened, &raw_obj.data, sig).is_err());

    // Non-terminal `gpgsig` header (placed between `committer` and `x-after`) strips cleanly
    // while preserving `-0000` and surrounding header order verbatim.
    let non_terminal_signed = format!(
        concat!(
            "tree {tree_id}\n",
            "author Raw Author <raw@example.invalid> 1700000000 -0000\n",
            "committer Raw Committer <raw@example.invalid> 1700000000 -0000\n",
            "gpgsig -----BEGIN SSH SIGNATURE-----\n",
            " line1\n",
            " -----END SSH SIGNATURE-----\n",
            "x-after preserved\n",
            "\n",
            "Body without trailing newline",
        ),
        tree_id = tree_id,
    )
    .into_bytes();
    let expected_stripped = format!(
        concat!(
            "tree {tree_id}\n",
            "author Raw Author <raw@example.invalid> 1700000000 -0000\n",
            "committer Raw Committer <raw@example.invalid> 1700000000 -0000\n",
            "x-after preserved\n",
            "\n",
            "Body without trailing newline",
        ),
        tree_id = tree_id,
    )
    .into_bytes();
    let nt_id =
        ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Commit, &non_terminal_signed).unwrap();
    let (nt_sig, nt_payload) = extract_commit_signature(&opened, nt_id).unwrap();
    assert_eq!(
        nt_sig,
        b"-----BEGIN SSH SIGNATURE-----\nline1\n-----END SSH SIGNATURE-----\n"
    );
    assert_eq!(nt_payload, expected_stripped);

    // Reject commits with multiple `gpgsig` headers.
    let dup_signed = format!(
        "tree {tree_id}\n\
author Raw Author <raw@example.invalid> 1700000000 -0000\n\
committer Raw Committer <raw@example.invalid> 1700000000 -0000\n\
gpgsig sig-one\n\
gpgsig sig-two\n\
\n\
dup\n"
    )
    .into_bytes();
    let dup_id = ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Commit, &dup_signed).unwrap();
    let dup_err = extract_commit_signature(&opened, dup_id).unwrap_err();
    assert!(dup_err.contains("multiple gpgsig"), "got: {dup_err}");

    // Unsigned commit whose body contains `gpgsig` must still be treated as unsigned!
    let unsigned_id =
        ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Commit, &raw_payload).unwrap();
    assert!(extract_commit_signature(&opened, unsigned_id).is_err());
}

#[test]
fn fallback_signature_uses_local_timezone_offset() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    run_git(&repo_dir, &["config", "user.name", "Local User"]);
    run_git(
        &repo_dir,
        &["config", "user.email", "local@example.invalid"],
    );
    commit_files(&repo_dir, &[("a.txt", "1\n")], "init");

    // 1. Direct unit check: fallback uses `local_offset_minutes(fallback_unix_secs)`,
    //    while explicit GIT_AUTHOR_DATE / GIT_COMMITTER_DATE still override it.
    let opened = open_default(&repo_dir);
    let fallback_ts = 1700000500i64;
    let sigs = resolve_signatures_from_records(
        &opened.effective_records,
        &SignatureEnv {
            fallback_unix_secs: fallback_ts,
            ..Default::default()
        },
    )
    .unwrap();
    let expected_off = local_offset_minutes(fallback_ts);
    assert_eq!(sigs.author.offset_minutes, expected_off);
    assert_eq!(sigs.committer.offset_minutes, expected_off);

    let explicit = resolve_signatures_from_records(
        &opened.effective_records,
        &SignatureEnv {
            author_date: Some("1700000500 -0700".to_string()),
            fallback_unix_secs: fallback_ts,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(explicit.author.offset_minutes, -420);
    assert_eq!(explicit.committer.offset_minutes, expected_off);

    // 2. Subprocess CLI check with non-UTC `TZ` (positive half-hour +0530 and negative -0500)
    //    proving real CLI commits use `localtime_r` (`tm_gmtoff`) instead of `+0000`!
    let run_tasks = |tz: &str, author_date: Option<&str>, args: &[&str]| {
        let mut cmd = tasks_cmd(&repo_dir, tmp.path());
        cmd.env("TZ", tz)
            .env_remove("GIT_AUTHOR_DATE")
            .env_remove("GIT_COMMITTER_DATE")
            .env_remove("GIT_AUTHOR_NAME")
            .env_remove("GIT_AUTHOR_EMAIL")
            .env_remove("GIT_COMMITTER_NAME")
            .env_remove("GIT_COMMITTER_EMAIL")
            .args(args);
        if let Some(d) = author_date {
            cmd.env("GIT_AUTHOR_DATE", d);
        }
        let out = cmd.output().expect("spawn tasks");
        assert!(
            out.status.success(),
            "tasks {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };

    // Bootstrap orphan refs/heads/tasks with `.tasks.yml` (local-only contract).
    let cfg_blob = run_git_stdin(
        &repo_dir,
        &["hash-object", "-w", "--stdin"],
        b"prefix: TZTEST\n",
    )
    .trim()
    .to_owned();
    let cfg_tree = run_git_stdin(
        &repo_dir,
        &["mktree"],
        format!("100644 blob {cfg_blob}\t.tasks.yml\n").as_bytes(),
    )
    .trim()
    .to_owned();
    let orphan_commit = run_git(
        &repo_dir,
        &["commit-tree", &cfg_tree, "-m", "chore: initialize tasks"],
    );
    run_git(
        &repo_dir,
        &["update-ref", "refs/heads/tasks", orphan_commit.trim(), ""],
    );

    run_tasks(
        "Asia/Kolkata",
        None,
        &["create", "Positive TZ", "--body", "body"],
    );
    let init_commit = run_git(&repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    let init_author = init_commit
        .lines()
        .find(|l| l.starts_with("author "))
        .unwrap();
    let init_committer = init_commit
        .lines()
        .find(|l| l.starts_with("committer "))
        .unwrap();
    assert!(
        init_author.ends_with(" +0530"),
        "expected +0530 author offset, got: {init_author}"
    );
    assert!(
        init_committer.ends_with(" +0530"),
        "expected +0530 committer offset, got: {init_committer}"
    );

    run_tasks("EST5", None, &["create", "Negative TZ", "--body", "body"]);
    let neg_commit = run_git(&repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    let neg_author = neg_commit
        .lines()
        .find(|l| l.starts_with("author "))
        .unwrap();
    let neg_committer = neg_commit
        .lines()
        .find(|l| l.starts_with("committer "))
        .unwrap();
    assert!(
        neg_author.ends_with(" -0500"),
        "expected -0500 author offset, got: {neg_author}"
    );
    assert!(
        neg_committer.ends_with(" -0500"),
        "expected -0500 committer offset, got: {neg_committer}"
    );

    run_tasks(
        "Asia/Kolkata",
        Some("1700000000 +0200"),
        &["create", "Override author date", "--body", "body"],
    );
    let ov_commit = run_git(&repo_dir, &["cat-file", "-p", "refs/heads/tasks"]);
    let ov_author = ov_commit
        .lines()
        .find(|l| l.starts_with("author "))
        .unwrap();
    let ov_committer = ov_commit
        .lines()
        .find(|l| l.starts_with("committer "))
        .unwrap();
    assert!(
        ov_author.ends_with(" +0200"),
        "expected +0200 explicit author offset, got: {ov_author}"
    );
    assert!(
        ov_committer.ends_with(" +0530"),
        "expected +0530 local committer offset, got: {ov_committer}"
    );
}

#[test]
fn raw_extract_commit_signature_roundtrip_with_negative_zero_encoding_and_mergetag() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    let c1 = commit_files(&repo_dir, &[("a.txt", "1\n")], "base");
    run_git(&repo_dir, &["checkout", "-b", "side"]);
    let c2 = commit_files(&repo_dir, &[("b.txt", "2\n")], "side");
    run_git(&repo_dir, &["checkout", "main"]);
    let opened = open_default(&repo_dir);
    let tree_id = opened
        .repo
        .find_commit(c2)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();

    // Realistic signed merge commit payload containing `-0000` timestamps,
    // `encoding`, and a multi-line `mergetag` header (with a nested PGP
    // signature block inside the tag object).
    let raw_payload = format!(
        concat!(
            "tree {tree_id}\n",
            "parent {c1}\n",
            "parent {c2}\n",
            "author Merge Author <author@example.invalid> 1700000100 -0000\n",
            "committer Merge Committer <committer@example.invalid> 1700000200 -0000\n",
            "encoding ISO-8859-1\n",
            "mergetag object {c2}\n",
            " type commit\n",
            " tag v1.2.3\n",
            " tagger Tagger <tagger@example.invalid> 1700000150 -0000\n",
            " \n",
            " Signed release tag\n",
            " -----BEGIN PGP SIGNATURE-----\n",
            " \n",
            " VEFHU0lH\n",
            " -----END PGP SIGNATURE-----\n",
            "\n",
            "Merge tag 'v1.2.3' into main\n",
        ),
        tree_id = tree_id,
        c1 = c1,
        c2 = c2,
    )
    .into_bytes();

    let commit_sig =
        b"-----BEGIN PGP SIGNATURE-----\n\nQ09NTUlUU0lH\n-----END PGP SIGNATURE-----\n";
    let signed_id = write_signed_commit(&opened, &raw_payload, commit_sig).unwrap();

    // Roundtrip extracts the commit's `gpgsig` (NOT the nested signature inside `mergetag`)
    // and reproduces the exact unsigned payload byte-for-byte.
    let (got_sig, got_payload) = extract_commit_signature(&opened, signed_id).unwrap();
    assert_eq!(got_sig, commit_sig);
    assert_eq!(got_payload, raw_payload);

    // Real `git fsck --strict` accepts our commit with `encoding`, `mergetag`, `-0000`, and `gpgsig`.
    run_git(
        &repo_dir,
        &[
            "update-ref",
            "refs/heads/mergetag-signed",
            &signed_id.to_string(),
        ],
    );
    run_git(&repo_dir, &["fsck", "--strict"]);

    // Also test a commit where `gpgsig` precedes `mergetag`: stripping `gpgsig`
    // leaves `encoding`, `mergetag`, and `-0000` untouched.
    let gpgsig_before_mergetag = format!(
        concat!(
            "tree {tree_id}\n",
            "parent {c1}\n",
            "parent {c2}\n",
            "author Merge Author <author@example.invalid> 1700000100 -0000\n",
            "committer Merge Committer <committer@example.invalid> 1700000200 -0000\n",
            "encoding ISO-8859-1\n",
            "gpgsig -----BEGIN SSH SIGNATURE-----\n",
            " U1NIU0lH\n",
            " -----END SSH SIGNATURE-----\n",
            "mergetag object {c2}\n",
            " type commit\n",
            " tag v1.2.3\n",
            " tagger Tagger <tagger@example.invalid> 1700000150 -0000\n",
            " \n",
            " Signed release tag\n",
            " -----BEGIN PGP SIGNATURE-----\n",
            " \n",
            " VEFHU0lH\n",
            " -----END PGP SIGNATURE-----\n",
            "\n",
            "Merge tag 'v1.2.3' into main\n",
        ),
        tree_id = tree_id,
        c1 = c1,
        c2 = c2,
    )
    .into_bytes();
    let ordered_id = ObjWrite::write_buf(
        &opened.repo,
        gix::objs::Kind::Commit,
        &gpgsig_before_mergetag,
    )
    .unwrap();
    let (got_ssh_sig, got_stripped) = extract_commit_signature(&opened, ordered_id).unwrap();
    assert_eq!(
        got_ssh_sig,
        b"-----BEGIN SSH SIGNATURE-----\nU1NIU0lH\n-----END SSH SIGNATURE-----\n"
    );
    assert_eq!(got_stripped, raw_payload);
}

#[test]
fn validate_index_format_bytes_and_edit_tree() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, false);
    commit_files(
        &repo_dir,
        &[("a/b.txt", "1\n"), ("keep.txt", "2\n")],
        "init",
    );

    // Valid real Git v2 and v4 indexes pass.
    let v2_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v2_bytes, gix::hash::Kind::Sha1).unwrap();
    run_git(&repo_dir, &["update-index", "--index-version", "4"]);
    let v4_bytes = fs::read(repo_dir.join(".git/index")).unwrap();
    validate_index_format_bytes(&v4_bytes, gix::hash::Kind::Sha1).unwrap();

    // Synthesize split (`link`), sparse (`sdir`), and unknown (`XXXX`) extensions -> must reject.
    let make_empty_index_with_ext = |sig: &[u8; 4]| {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"DIRC");
        buf.extend_from_slice(&2u32.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(sig);
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(&[0u8; 20]);
        buf
    };
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"link"), gix::hash::Kind::Sha1)
            .unwrap_err()
            .contains("split")
    );
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"sdir"), gix::hash::Kind::Sha1)
            .unwrap_err()
            .contains("sparse")
    );
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"XXXX"), gix::hash::Kind::Sha1)
            .unwrap_err()
            .contains("unsupported Git index extension")
    );
    assert!(
        validate_index_format_bytes(&make_empty_index_with_ext(b"TREE"), gix::hash::Kind::Sha1)
            .is_ok()
    );

    // edit_tree: nested upsert + delete pruning empty subdir.
    let opened = open_default(&repo_dir);
    let head_tree = opened
        .repo
        .head_commit()
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let new_blob = opened.repo.write_blob(b"exec\n").unwrap().detach();
    let edited = edit_tree(
        &opened,
        Some(head_tree),
        &[
            TreeEdit {
                path: "a/b.txt".into(),
                entry: None,
            },
            TreeEdit {
                path: "bin/run.sh".into(),
                entry: Some((new_blob, 0o100755)),
            },
        ],
    )
    .unwrap();
    let changes = tree_changes(&opened, Some(head_tree), Some(edited), 0)
        .unwrap()
        .0;
    let names: Vec<_> = changes
        .iter()
        .map(|c| {
            c.after
                .as_ref()
                .or(c.before.as_ref())
                .unwrap()
                .name
                .as_str()
        })
        .collect();
    assert!(
        names.contains(&"a") && names.contains(&"bin"),
        "got: {names:?}"
    );
    // Reject invalid literal path `.git/evil`.
    assert!(
        edit_tree(
            &opened,
            Some(head_tree),
            &[TreeEdit {
                path: ".git/evil".into(),
                entry: Some((new_blob, 0o100644)),
            }],
        )
        .is_err()
    );
}
