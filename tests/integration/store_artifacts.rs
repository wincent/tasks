use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use crate::common::make_fifo;
use crate::fixtures::{
    PtyRunConfig, clean_env, init_tasks_repo, invoke_cli, run_git, run_tasks_stdout_pty,
    sig_env_at as sig_env, test_sig_env,
};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::inspect::reference_exact;
use tasks::store::{BRANCH, TaskStore};
use tempfile::TempDir;

fn init_store_artifact_repo(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let (root, home) = init_tasks_repo(tmp, "EXAMPLE");
    let (code, _, err) = invoke_cli(&root, &home, &["create", "Artifacts", "--body", "Evidence"]);
    assert_eq!(code, 0, "{err}");
    (root, home)
}

#[test]
fn store_artifacts_rejects_concurrent_archive_of_task() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_tasks_repo(&tmp, "CONC");

    let (code, _, err) = invoke_cli(&repo, &home, &["create", "Race target", "--body", "desc"]);
    assert_eq!(code, 0, "{err}");

    let env = clean_env(&home);
    let opened_store = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store_handle = TaskStore::open(&opened_store, &env).unwrap();
    let task = store_handle.read(1).unwrap();
    assert!(!task.archived);

    // Concurrently archive task 1 via a separate CLI call while store_handle still holds old head_id.
    let (code, _, err) = invoke_cli(&repo, &home, &["archive", "1"]);
    assert_eq!(code, 0, "concurrent archive failed: {err}");
    let head_after_archive = reference_exact(&opened_store, BRANCH).unwrap().id.unwrap();

    // Attempting store_artifacts on the stale handle must fail.
    let err = store_handle
        .store_artifacts(
            &task,
            &[("report.txt".to_string(), b"benchmark\n".to_vec())],
            &sig_env(1_700_000_020),
        )
        .unwrap_err();
    assert!(
        err.contains("tasks ref differs") || err.contains("archived"),
        "expected concurrent-archive rejection, got: {err}"
    );
    assert_eq!(
        reference_exact(&opened_store, BRANCH).unwrap().id.unwrap(),
        head_after_archive,
        "refs/heads/tasks must remain at archived commit"
    );
    assert!(
        fs::symlink_metadata(repo.join("tasks/storage")).is_err(),
        "no artifact files should be written"
    );
}

#[test]
fn store_artifacts_rejects_batch_duplicates() {
    let tmp = TempDir::new().unwrap();
    let (repo, home) = init_store_artifact_repo(&tmp);
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
    let mut store = TaskStore::open(&opened, &env).unwrap();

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
fn store_rejects_symlinks_directories_and_fifos() {
    let tmp = TempDir::new().unwrap();
    let (root, home) = init_store_artifact_repo(&tmp);

    let secret = home.join("secret.txt");
    fs::write(&secret, "secret\n").unwrap();
    let sym = home.join("link.txt");
    symlink(&secret, &sym).unwrap();
    let dangling = home.join("dangling.txt");
    symlink(home.join("does-not-exist"), &dangling).unwrap();
    let dir = home.join("subdir");
    fs::create_dir(&dir).unwrap();
    let fifo = home.join("art.fifo");
    make_fifo(&fifo);

    for bad in [&sym, &dangling, &dir, &fifo] {
        let raw = bad.to_str().unwrap();
        let (code, out, err) = invoke_cli(&root, &home, &["store", "1", raw]);
        assert_eq!(code, 1, "bad={raw} out={out:?} err={err:?}");
        assert_eq!(
            err,
            format!("tasks: artifact must be a regular file: {raw:?}\n")
        );
    }
}

#[test]
fn store_accepts_regular_file_over_16_mib() {
    let tmp = TempDir::new().unwrap();
    let (root, home) = init_store_artifact_repo(&tmp);

    let big = home.join("large-17m.bin");
    fs::write(&big, vec![0x5Au8; 17 << 20]).unwrap();
    let (code, out, err) = invoke_cli(&root, &home, &["store", "1", big.to_str().unwrap()]);
    assert_eq!(code, 0, ">16 MiB store failed: {err}");
    assert_eq!(out, "tasks/storage/EXAMPLE-1/large-17m.bin\n");
}

#[test]
fn store_reports_preopen_collisions_before_opening_inputs() {
    let tmp = TempDir::new().unwrap();
    let (root, home) = init_store_artifact_repo(&tmp);

    for (name, content) in [("alpha.txt", "alpha\n"), ("beta.bin", "beta\n")] {
        let path = home.join(name);
        fs::write(&path, content).unwrap();
        let (code, _, err) = invoke_cli(&root, &home, &["store", "1", path.to_str().unwrap()]);
        assert_eq!(code, 0, "{err}");
    }

    // None of these input paths exist on disk, yet collisions are checked across
    // the whole batch before opening any file.
    let (code, out, err) = invoke_cli(
        &root,
        &home,
        &[
            "store",
            "1",
            "missing/alpha.txt",
            "one/same",
            "two/same",
            "non-colliding-missing-file",
            "other/beta.bin",
        ],
    );
    assert_eq!(code, 1);
    assert!(out.is_empty(), "out={out:?}");
    for expected in [
        "Colliding input: \"missing/alpha.txt\"\n",
        "Colliding input: \"one/same\"\n",
        "Colliding input: \"two/same\"\n",
        "Colliding input: \"other/beta.bin\"\n",
        "Stored artifacts for EXAMPLE-1:\n",
        "tasks/storage/EXAMPLE-1/alpha.txt\n",
        "tasks/storage/EXAMPLE-1/beta.bin\n",
        "tasks: artifact filenames collide; rename conflicting files and retry the whole batch\n",
    ] {
        assert!(
            err.contains(expected),
            "missing {expected:?} in stderr:\n{err}"
        );
    }
    assert!(
        !err.contains("non-colliding-missing-file"),
        "reported non-colliding input in stderr:\n{err}"
    );
}

#[test]
fn store_sanitizes_control_chars_on_tty_listing_and_preserves_piped() {
    let tmp = TempDir::new().unwrap();
    let (root, home) = init_store_artifact_repo(&tmp);

    // Commit a dirty artifact name directly in tasks/ for listing defense-in-depth.
    let dirty_name = "evil-\x1b]52;c;ZGF0YQ==\x07\u{009b}31m.txt";
    let tasks_dir = root.join("tasks");
    let storage_dir = tasks_dir.join("storage/EXAMPLE-1");
    fs::create_dir_all(&storage_dir).unwrap();
    fs::write(storage_dir.join(dirty_name), "payload\n").unwrap();
    run_git(
        &tasks_dir,
        &["add", &format!("storage/EXAMPLE-1/{dirty_name}")],
    );
    run_git(&tasks_dir, &["commit", "-m", "seed control artifact"]);

    let (code, tty_list, err) = run_tasks_stdout_pty(
        &root,
        &home,
        &["store", "1"],
        PtyRunConfig::interactive(&[]).with_term(Some("dumb")),
    );
    assert_eq!(code, 0, "err={err}");
    assert!(
        !tty_list.contains('\x1b') && !tty_list.contains('\x07') && !tty_list.contains('\u{009b}'),
        "TTY store listing leaked control chars: {tty_list:?}"
    );
    assert!(
        tty_list.contains("tasks/storage/EXAMPLE-1/evil-.txt\n"),
        "tty_list={tty_list:?}"
    );

    // Piped listing preserves raw bytes.
    let (code, piped_list, _) = invoke_cli(&root, &home, &["store", "1"]);
    assert_eq!(code, 0);
    assert!(piped_list.contains(dirty_name), "piped_list={piped_list:?}");
}

#[test]
fn store_sanitizes_control_chars_on_tty_save_from_control_subdir() {
    let tmp = TempDir::new().unwrap();
    let (root, home) = init_store_artifact_repo(&tmp);

    // Saving from a subdirectory whose relative path back to tasks/ traverses
    // a directory name containing ANSI/control bytes sanitizes TTY stdout.
    let ctrl_dir = root.join("sub-\x1b[31m\x07dir");
    fs::create_dir(&ctrl_dir).unwrap();
    let nested_art = ctrl_dir.join("clean.txt");
    fs::write(&nested_art, "ok\n").unwrap();
    let (code, tty_save, err) = run_tasks_stdout_pty(
        &ctrl_dir,
        &home,
        &["store", "1", "clean.txt"],
        PtyRunConfig::interactive(&[]).with_term(Some("dumb")),
    );
    assert_eq!(code, 0, "err={err}");
    assert_eq!(tty_save, "../tasks/storage/EXAMPLE-1/clean.txt\n");
}

#[test]
fn store_sanitizes_control_chars_on_tty_save_across_linked_worktree() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // Test a repo rooted under a directory with ANSI/control chars so
    // `store 1 <file>` saving prints a path containing that directory name when
    // run from an external linked worktree, verifying saving sanitizes TTY stdout.
    let ctrl_repo = home.join("repo-\x1b[31m\x07ansi");
    fs::create_dir(&ctrl_repo).unwrap();
    run_git(&ctrl_repo, &["init", "-b", "main"]);
    fs::write(ctrl_repo.join("README.md"), "hi\n").unwrap();
    run_git(&ctrl_repo, &["add", "README.md"]);
    run_git(&ctrl_repo, &["commit", "-m", "init"]);
    let d_env = clean_env(home);
    let opened = open_fail_closed(&ctrl_repo, &d_env, &OpenHooks::default()).unwrap();
    let sig_env = test_sig_env();
    TaskStore::init(&opened, &d_env, "CTRL", None, &sig_env, true).unwrap();
    drop(opened);
    let (code, _, err) = invoke_cli(&ctrl_repo, home, &["create", "T", "--body", "B"]);
    assert_eq!(code, 0, "{err}");

    let linked = home.join("linked-wt");
    run_git(
        &ctrl_repo,
        &["worktree", "add", "-b", "feat", linked.to_str().unwrap()],
    );
    let saved_in = linked.join("saved.txt");
    fs::write(&saved_in, "hello\n").unwrap();
    let (code, tty_save_out, err) = run_tasks_stdout_pty(
        &linked,
        home,
        &["store", "1", "saved.txt"],
        PtyRunConfig::interactive(&[]).with_term(Some("dumb")),
    );
    assert_eq!(code, 0, "err={err}");
    assert!(
        !tty_save_out.contains('\x1b') && !tty_save_out.contains('\x07'),
        "TTY store save leaked control chars: {tty_save_out:?}"
    );
    assert_eq!(
        tty_save_out,
        "../repo-ansi/tasks/storage/CTRL-1/saved.txt\n"
    );
}
