use std::fs;

use crate::fixtures::{
    BareRepoWorktreesLayout, add_task_worktree, clean_env, create_task_record, init_tasks_repo,
    init_tasks_repo_with, invoke_cli as invoke, run_git, test_sig_env, write_executable,
};
use tasks::cli::workflow::merge_task;
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::reference_exact;
use tasks::store::TaskStore;
use tasks::transactions::{commit_buffer, write_signed_commit};
use tasks::worktrees::ActorSignature;
use tempfile::TempDir;

#[test]
fn merge_verify_signatures_refuses_unsigned_and_ff_only_case_insensitive() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(&repo, &home, &["create", "Task One", "--body", "Details"]);
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-1", "task/mrg-1", "main");
    fs::write(wt.join("task.txt"), "work\n").unwrap();
    run_git(&wt, &["add", "task.txt"]);
    run_git(&wt, &["commit", "-m", "task work"]);
    fs::write(repo.join("main.txt"), "main\n").unwrap();
    run_git(&repo, &["add", "main.txt"]);
    run_git(&repo, &["commit", "-m", "advance main"]);

    // 1. `merge.verifySignatures = true` refuses unsigned task tip.
    run_git(&repo, &["config", "merge.verifySignatures", "true"]);
    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(err.contains("not signed"), "got: {err}");
    run_git(&repo, &["config", "--unset", "merge.verifySignatures"]);

    // 2. `merge.ff = ONLY` (case-insensitive) refuses diverged merge.
    run_git(&repo, &["config", "merge.ff", "ONLY"]);
    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 1);
    assert!(err.contains("merge.ff=only"), "got: {err}");
}

#[test]
fn diverged_three_way_signed_merge_passes_fsck() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");
    let (code, _, err) = invoke(
        &repo,
        &home,
        &["create", "Diverged merge", "--body", "Body"],
    );
    assert_eq!(code, 0, "{err}");

    let wt = add_task_worktree(&repo, &tmp, "wt-1", "task/mrg-1", "main");
    fs::write(wt.join("side.txt"), "from-task\n").unwrap();
    run_git(&wt, &["add", "side.txt"]);
    run_git(&wt, &["commit", "-m", "task side"]);

    // Advance main so merge must create a 3-way tree and 2-parent merge commit.
    fs::write(repo.join("main-only.txt"), "from-main\n").unwrap();
    run_git(&repo, &["add", "main-only.txt"]);
    run_git(&repo, &["commit", "-m", "main side"]);

    // Configure fake GPG signer so `merge_task` signs the 3-way merge commit.
    let fake_gpg = tmp.path().join("fake-gpg-sign.sh");
    write_executable(
        &fake_gpg,
        "#!/bin/sh\ncat >/dev/null\nprintf '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 AAAA\\n' >&2\nprintf -- '-----BEGIN PGP SIGNATURE-----\\n\\nQUJDRA==\\n-----END PGP SIGNATURE-----\\n'\n",
    );
    run_git(&repo, &["config", "commit.gpgsign", "true"]);
    run_git(
        &repo,
        &["config", "gpg.program", fake_gpg.to_str().unwrap()],
    );

    let (code, out, err) = invoke(&repo, &home, &["merge", "1"]);
    assert_eq!(code, 0, "diverged signed 3-way merge failed: {err}");
    assert!(
        out.contains("MRG-1 (Diverged merge) merged into local main."),
        "got: {out}"
    );
    assert!(repo.join("side.txt").exists());
    assert!(repo.join("main-only.txt").exists());
    let head_obj = run_git(&repo, &["cat-file", "-p", "HEAD"]);
    assert!(
        head_obj.contains("gpgsig "),
        "merge commit was not signed:\n{head_obj}"
    );
    run_git(&repo, &["fsck", "--strict"]);
}

#[test]
fn publish_merge_emits_missing_ssh_revocation_file_warning_to_stderr() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "MRG");

    let (code, _, err) = invoke(
        &repo,
        &home,
        &["create", "Signed task", "--body", "Details"],
    );
    assert_eq!(code, 0, "{err}");

    let wt_dir = add_task_worktree(&repo, &tmp, "wt-sig-1", "task/mrg-1", "main");
    fs::write(wt_dir.join("signed.txt"), "signed work\n").unwrap();
    run_git(&wt_dir, &["add", "signed.txt"]);
    run_git(&wt_dir, &["commit", "-m", "unsigned placeholder"]);

    // Replace tip of task/mrg-1 with a commit carrying SSH signature armor.
    let env = clean_env(&home);
    let signed_tip = {
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let cur_id = reference_exact(&opened, "refs/heads/task/mrg-1")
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
            "signed task commit\n",
        )
        .unwrap();
        let sig = b"-----BEGIN SSH SIGNATURE-----\n\nQUJDRA==\n-----END SSH SIGNATURE-----\n";
        write_signed_commit(&opened, &payload, sig).unwrap()
    };
    run_git(&wt_dir, &["reset", "--hard", &signed_tip.to_string()]);

    let allowed = tmp.path().join("allowed_signers");
    fs::write(&allowed, "alice@example.invalid ssh-ed25519 AAAA\n").unwrap();
    let fake_ssh = tmp.path().join("fake-ssh-verify.sh");
    write_executable(
        &fake_ssh,
        r#"#!/bin/sh
if [ "$2" = "find-principals" ]; then
    echo 'alice@example.invalid'
    exit 0
fi
cat >/dev/null
echo 'Good "git" signature for alice@example.invalid with ED25519 key SHA256:abc'
"#,
    );

    let missing_revocation = tmp.path().join("missing_revocations");
    run_git(&repo, &["config", "merge.verifySignatures", "true"]);
    run_git(&repo, &["config", "gpg.format", "ssh"]);
    run_git(
        &repo,
        &["config", "gpg.ssh.program", fake_ssh.to_str().unwrap()],
    );
    run_git(
        &repo,
        &[
            "config",
            "gpg.ssh.allowedSignersFile",
            allowed.to_str().unwrap(),
        ],
    );
    run_git(
        &repo,
        &[
            "config",
            "gpg.ssh.revocationFile",
            missing_revocation.to_str().unwrap(),
        ],
    );

    let (code, _, err) = invoke(&repo, &home, &["merge", "1"]);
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

#[test]
fn merge_task_syncs_linked_and_primary_destination_worktrees_and_preflights_before_publish() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo_with(&tmp, "T", Some("main"), true).0;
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
fn merge_task_unchecked_out_dest_passes_common_dir_to_verifier() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo_with(&tmp, "T", Some("main"), true).0;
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
    write_executable(
        &fake_ssh,
        &format!(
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
    );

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
}

#[test]
fn merge_task_unchecked_out_dest_passes_common_dir_to_signer() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = init_tasks_repo_with(&tmp, "T", Some("main"), true).0;
    let env = clean_env(tmp.path());
    let common_dir = fs::canonicalize(repo_dir.join(".git")).unwrap();

    // Advance `topic/unchecked` by one commit ahead of `main`, then switch back
    // to `main` so `topic/unchecked` is unchecked out and diverged from `task/t-1`.
    run_git(&repo_dir, &["checkout", "-b", "topic/unchecked", "main"]);
    fs::write(repo_dir.join("topic-base.txt"), "topic\n").unwrap();
    run_git(&repo_dir, &["add", "topic-base.txt"]);
    run_git(&repo_dir, &["commit", "-m", "advance topic"]);
    run_git(&repo_dir, &["checkout", "main"]);

    let topic_tip_before = {
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        reference_exact(&opened, "refs/heads/topic/unchecked")
            .unwrap()
            .id
            .unwrap()
    };

    let signer_pwd_log = tmp.path().join("signer-pwd.log");
    let fake_gpg_sign = tmp.path().join("fake-gpg-sign.sh");
    write_executable(
        &fake_gpg_sign,
        &format!(
            r#"#!/bin/sh
pwd -P >> "{pwd_log}"
cat >/dev/null
printf '[GNUPG:] SIG_CREATED D 1 8 00 1717245000 AAAA\n' >&2
printf -- '-----BEGIN PGP SIGNATURE-----\n\nQUJDRA==\n-----END PGP SIGNATURE-----\n'
"#,
            pwd_log = signer_pwd_log.display()
        ),
    );
    let topic_cfg = tmp.path().join("topic-signing.gitconfig");
    fs::write(
        &topic_cfg,
        format!(
            "[commit]\n\tgpgsign = true\n[gpg]\n\tformat = openpgp\n\tprogram = {}\n",
            fake_gpg_sign.display()
        ),
    )
    .unwrap();
    run_git(
        &repo_dir,
        &[
            "config",
            "includeIf.onbranch:topic/unchecked.path",
            topic_cfg.to_str().unwrap(),
        ],
    );

    // Create task 1 from `main` (behind `topic/unchecked`, forcing a 3-way merge!).
    create_task_record(
        &repo_dir,
        &env,
        "T",
        1,
        "Diverged signed unchecked merge",
        Some("topic/unchecked"),
    );
    run_git(&repo_dir, &["branch", "task/t-1", "main"]);
    let wt_t1 = tmp.path().join("wt-t1");
    run_git(
        &repo_dir,
        &["worktree", "add", wt_t1.to_str().unwrap(), "task/t-1"],
    );
    fs::write(wt_t1.join("side2.txt"), "side2\n").unwrap();
    run_git(&wt_t1, &["add", "side2.txt"]);
    run_git(&wt_t1, &["commit", "-m", "side2"]);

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

    let signer_pwds = fs::read_to_string(&signer_pwd_log).unwrap();
    let expected_dir = common_dir.to_string_lossy();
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
    let merge_commit = opened.repo.find_commit(topic_tip_after).unwrap();
    assert_eq!(
        merge_commit.parent_ids().count(),
        2,
        "expected a 3-way merge commit on topic/unchecked"
    );
}

#[test]
fn merge_task_bare_repo_worktrees_layout_syncs_linked_dest_worktree() {
    let tmp = TempDir::new().unwrap();
    let layout = BareRepoWorktreesLayout::init_tasks(&tmp, "B", Some("main"), true);
    let env = clean_env(&layout.home);
    create_task_record(&layout.main_wt, &env, "B", 1, "Bare layout merge", None);
    run_git(&layout.main_wt, &["branch", "task/b-1", "main"]);
    let wt_b1 = layout.container.join("wt-b1");
    run_git(
        &layout.main_wt,
        &["worktree", "add", wt_b1.to_str().unwrap(), "task/b-1"],
    );
    fs::write(wt_b1.join("bare-sync.txt"), "synced\n").unwrap();
    run_git(&wt_b1, &["add", "bare-sync.txt"]);
    run_git(&wt_b1, &["commit", "-m", "add bare-sync"]);

    // Merge from `wt_b1` (NOT `main_wt`) in a bare repository + worktrees layout.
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
        fs::read_to_string(layout.main_wt.join("bare-sync.txt")).unwrap(),
        "synced\n"
    );
    assert!(
        run_git(&layout.main_wt, &["status", "--porcelain"])
            .trim()
            .is_empty()
    );
}
