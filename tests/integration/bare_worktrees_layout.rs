use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::common::{ProcessGroupGuard, pid_alive};
use crate::fixtures::{
    BareRepoWorktreesLayout, CliOpts, clean_env, init_tasks_repo, invoke_cli, invoke_cli_with,
    mock_pi_session_script, parse_bg_pid, prepend_path, run_git, sig_env_at as sig_env, tasks_cmd,
    wait_until, write_executable,
};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{OpenHooks, open_fail_closed};
use tasks::store::{BRANCH, TaskStore};
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

#[test]
fn bare_repo_rejects_all_mutating_store_commands_and_allows_reads() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let bare = tmp.path().join("bare.git");
    fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare", "-b", "main"]);
    run_git(&bare, &["config", "user.name", "Tester"]);
    run_git(&bare, &["config", "user.email", "tester@example.invalid"]);

    let env = clean_env(&home);
    let opened = open_fail_closed(&bare, &env, &OpenHooks::default()).unwrap();
    let mut store =
        TaskStore::init(&opened, &env, "BARE", None, &sig_env(1_700_000_000), false).unwrap();
    store
        .commit_changes(
            &[
                (
                    "BARE-1 Active.md",
                    b"# BARE-1: Active\n\nStatus: open\n\n## Description\n\nDesc.\n",
                ),
                (
                    "archive/0/BARE-2 Archived.md",
                    b"# BARE-2: Archived\n\nStatus: done\n\n## Description\n\nDesc.\n",
                ),
            ],
            &[],
            "seed bare tasks",
            &sig_env(1_700_000_010),
        )
        .unwrap();
    drop(store);
    drop(opened);

    // Read-only commands (`list`, `store 1`, dry-run `cleanup`) succeed in a bare repository.
    let (code, out, err) = invoke_cli(&bare, &home, &["list"]);
    assert_eq!(code, 0, "bare list failed: {err}");
    assert!(out.contains("BARE-1"), "got: {out}");
    let (code, _, err) = invoke_cli(&bare, &home, &["store", "1"]);
    assert_eq!(code, 0, "bare read-only store listing failed: {err}");
    let (code, _, err) = invoke_cli(&bare, &home, &["cleanup"]);
    assert_eq!(code, 0, "bare dry-run cleanup failed: {err}");

    // Every mutating or launching command must fail closed and never create sibling
    // `tasks/` or `.agent-worktrees/` directories outside `bare.git`.
    let artifact = tmp.path().join("note.txt");
    fs::write(&artifact, b"hi\n").unwrap();
    let artifact_arg = artifact.to_str().unwrap();

    for cmd in [
        &["init"][..],
        &["create", "New", "--body", "b"][..],
        &["edit", "1", "--title", "Updated"][..],
        &["close", "1", "--body", "done"][..],
        &["comment", "1", "--body", "note"][..],
        &["archive", "1"][..],
        &["unarchive", "2"][..],
        &["store", "1", artifact_arg][..],
        &["go", "Launch blocked"][..],
        &["run", "1"][..],
        &["pi", "1"][..],
        &["merge"][..],
        &["merge", "1"][..],
        &["cleanup", "--apply"][..],
    ] {
        let (code, _, err) = invoke_cli(&bare, &home, cmd);
        assert_eq!(code, 1, "bare repo must reject `{cmd:?}`");
        assert!(
            err.contains("run task commands from a worktree or project root"),
            "unexpected error for `{cmd:?}`: {err}"
        );
    }

    // Confirmed `archive --query` in bare repo also rejects.
    let (code, _, err) = invoke_cli_with(
        &bare,
        &["archive", "--query", "status:open"],
        CliOpts {
            stdin_data: Some(b"yes\n"),
            terminal_status_env: Some("0"),
            ..CliOpts::styled_tty(&home, 80)
        },
    );
    assert_eq!(code, 1, "confirmed bare archive --query must fail");
    assert!(
        err.contains("run task commands from a worktree or project root"),
        "got: {err}"
    );
    assert!(
        fs::symlink_metadata(tmp.path().join("tasks")).is_err(),
        "bare repo rejections must never materialize sibling tasks/"
    );
    assert!(
        fs::symlink_metadata(tmp.path().join(".agent-worktrees")).is_err(),
        "bare repo rejections must never materialize sibling .agent-worktrees/"
    );

    // Stray `.git` gitlink files pointing to a bare repository outside the directory
    // must also be rejected (both `bare.git` and another directory's bare `.git`).
    let gitlink_bare = tmp.path().join("gitlink-bare");
    fs::create_dir_all(&gitlink_bare).unwrap();
    fs::write(
        gitlink_bare.join(".git"),
        format!("gitdir: {}\n", bare.display()),
    )
    .unwrap();
    let (code, _, err) = invoke_cli(&gitlink_bare, &home, &["create", "Blocked", "--body", "b"]);
    assert_eq!(code, 1, "gitlink to bare.git must fail");
    assert!(
        err.contains("run task commands from a worktree or project root"),
        "got: {err}"
    );

    let other_container = tmp.path().join("other-container");
    let other_dot_git = other_container.join(".git");
    fs::create_dir_all(&other_container).unwrap();
    run_git(
        &other_container,
        &["init", "--bare", other_dot_git.to_str().unwrap()],
    );
    let gitlink_other = tmp.path().join("gitlink-other");
    fs::create_dir_all(&gitlink_other).unwrap();
    fs::write(
        gitlink_other.join(".git"),
        format!("gitdir: {}\n", other_dot_git.display()),
    )
    .unwrap();
    let (code, _, err) = invoke_cli(&gitlink_other, &home, &["create", "Blocked", "--body", "b"]);
    assert_eq!(code, 1, "gitlink to foreign bare .git must fail");
    assert!(
        err.contains("run task commands from a worktree or project root"),
        "got: {err}"
    );

    // Invocations from inside a normal repository's `.git` directory also fail closed
    // on all mutating/launching commands while allowing read-only commands.
    let (normal_repo, normal_home) = init_tasks_repo(&tmp, "NRM");
    let (code, _, err) = invoke_cli(
        &normal_repo,
        &normal_home,
        &["create", "Seed", "--body", "b"],
    );
    assert_eq!(code, 0, "{err}");
    let normal_dot_git = normal_repo.join(".git");
    let (code, out, err) = invoke_cli(&normal_dot_git, &normal_home, &["list"]);
    assert_eq!(code, 0, "list inside .git failed: {err}");
    assert!(out.contains("NRM-1"), "{out}");
    let (code, _, err) = invoke_cli(&normal_dot_git, &normal_home, &["cleanup"]);
    assert_eq!(code, 0, "dry-run cleanup inside .git failed: {err}");

    let normal_head_before = run_git(&normal_repo, &["rev-parse", BRANCH]);
    for cmd in [
        &["init"][..],
        &["create", "Blocked", "--body", "b"][..],
        &["edit", "1", "--title", "Blocked"][..],
        &["close", "1", "--body", "done"][..],
        &["comment", "1", "--body", "note"][..],
        &["archive", "1"][..],
        &["store", "1", artifact_arg][..],
        &["go", "Blocked"][..],
        &["run", "1"][..],
        &["pi", "1"][..],
        &["merge", "1"][..],
        &["cleanup", "--apply"][..],
    ] {
        let (code, _, err) = invoke_cli(&normal_dot_git, &normal_home, cmd);
        assert_eq!(code, 1, "normal .git/ must reject `{cmd:?}`");
        assert!(
            err.contains("run task commands from a worktree or project root"),
            "unexpected error for `{cmd:?}` inside .git/: {err}"
        );
    }
    assert_eq!(
        run_git(&normal_repo, &["rev-parse", BRANCH]),
        normal_head_before
    );
}

#[test]
fn bare_repo_worktrees_root_init_materializes_tasks_and_exclude() {
    let tmp = TempDir::new().unwrap();
    let layout = BareRepoWorktreesLayout::init_tasks(&tmp, "BARE", None, false);

    let (code, out, err) = invoke_cli(&layout.container, &layout.home, &["init"]);
    assert_eq!(
        code, 0,
        "init from bare repository + worktrees root failed: {err}"
    );
    let tasks_dir = layout.container.join("tasks");
    assert!(
        tasks_dir.is_dir(),
        "expected tasks checkout at {tasks_dir:?}"
    );
    assert_eq!(
        fs::canonicalize(out.trim()).unwrap(),
        fs::canonicalize(&tasks_dir).unwrap()
    );
    assert!(
        fs::read_to_string(layout.bare_git.join("info/exclude"))
            .unwrap()
            .lines()
            .any(|l| l == "/tasks/"),
        "expected /tasks/ in .git/info/exclude"
    );
}

#[test]
fn bare_repo_worktrees_root_allows_task_lifecycle_and_store_commands() {
    let tmp = TempDir::new().unwrap();
    let layout = BareRepoWorktreesLayout::init_tasks(&tmp, "BARE", None, true);

    let (code, out, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["create", "Task one", "--body", "Body 1"],
    );
    assert_eq!(
        code, 0,
        "create from bare repository + worktrees root failed: {err}"
    );
    assert!(Path::new(out.trim()).is_file(), "got: {out}");

    let (code, out, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["comment", "1", "--body", "Comment from container root"],
    );
    assert_eq!(
        code, 0,
        "comment from bare repository + worktrees root failed: {err}"
    );
    assert!(Path::new(out.trim()).is_file(), "got: {out}");

    let (code, out, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["edit", "1", "--title", "Task one renamed"],
    );
    assert_eq!(
        code, 0,
        "edit from bare repository + worktrees root failed: {err}"
    );
    assert!(out.contains("BARE-1 Task one renamed.md"), "got: {out}");
    assert!(Path::new(out.trim()).is_file(), "got: {out}");

    let artifact = tmp.path().join("evidence.txt");
    fs::write(&artifact, b"data\n").unwrap();
    let artifact_arg = artifact.to_str().unwrap();

    let (code, out, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["store", "1", artifact_arg],
    );
    assert_eq!(
        code, 0,
        "write-mode store from bare repository + worktrees root failed: {err}"
    );
    assert_eq!(
        out.trim(),
        "tasks/storage/BARE-1/evidence.txt",
        "relative artifact path from container root should be anchored to container"
    );
    assert!(layout.container.join(out.trim()).is_file());

    let (code, out, err) = invoke_cli(&layout.container, &layout.home, &["store", "1"]);
    assert_eq!(
        code, 0,
        "read-only store from bare repository + worktrees root failed: {err}"
    );
    assert_eq!(out.trim(), "tasks/storage/BARE-1/evidence.txt");

    let (code, out, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["close", "1", "--body", "Closing note"],
    );
    assert_eq!(
        code, 0,
        "close from bare repository + worktrees root failed: {err}"
    );
    assert!(Path::new(out.trim()).is_file(), "got: {out}");

    let (code, out, err) = invoke_cli(&layout.container, &layout.home, &["archive", "1"]);
    assert_eq!(
        code, 0,
        "archive from bare repository + worktrees root failed: {err}"
    );
    assert!(
        out.contains("archive/0/BARE-1 Task one renamed.md"),
        "got: {out}"
    );

    let (code, out, err) = invoke_cli(&layout.container, &layout.home, &["unarchive", "1"]);
    assert_eq!(
        code, 0,
        "unarchive from bare repository + worktrees root failed: {err}"
    );
    assert!(out.contains("BARE-1 Task one renamed.md"), "got: {out}");

    let (code, out, err) = invoke_cli_with(
        &layout.container,
        &["archive", "--query", "status:closed"],
        CliOpts {
            stdin_data: Some(b"yes\n"),
            terminal_status_env: Some("0"),
            ..CliOpts::styled_tty(&layout.home, 80)
        },
    );
    assert_eq!(
        code, 0,
        "archive --query from bare repository + worktrees root failed: {err}"
    );
    assert!(out.contains("Archived 1 task(s)."), "got: {out}");
}

#[test]
fn bare_repo_worktrees_root_merge_requires_number_and_cleanup_applies() {
    let tmp = TempDir::new().unwrap();
    let layout = BareRepoWorktreesLayout::init_tasks(&tmp, "BARE", None, true);

    let (code, _, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["create", "Merge from container", "--body", "Ship it"],
    );
    assert_eq!(code, 0, "create 1 failed: {err}");
    let wt_b1 = layout.container.join(".agent-worktrees/bare-1");
    fs::create_dir_all(wt_b1.parent().unwrap()).unwrap();
    run_git(
        &layout.bare_git,
        &[
            "worktree",
            "add",
            "-b",
            "task/bare-1",
            wt_b1.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(wt_b1.join("shipped.txt"), "from container\n").unwrap();
    run_git(&wt_b1, &["add", "shipped.txt"]);
    run_git(&wt_b1, &["commit", "-m", "feat: bare-1"]);

    // Point bare HEAD at `refs/heads/task/bare-1` to prove `tasks merge` without NUMBER
    // ignores bare HEAD rather than accidentally inferring task 1.
    let saved_bare_head = fs::read(layout.bare_git.join("HEAD")).unwrap();
    fs::write(
        layout.bare_git.join("HEAD"),
        b"ref: refs/heads/task/bare-1\n",
    )
    .unwrap();
    let (code, _, err) = invoke_cli(&layout.container, &layout.home, &["merge"]);
    assert_eq!(code, 1, "merge without NUMBER in bare container must fail");
    assert!(
        err.contains("cannot infer task from current branch; use `tasks merge NUMBER`"),
        "got: {err}"
    );
    fs::write(layout.bare_git.join("HEAD"), &saved_bare_head).unwrap();

    let (code, out, err) = invoke_cli(&layout.container, &layout.home, &["merge", "1"]);
    assert_eq!(
        code, 0,
        "merge 1 from bare repository + worktrees root failed: {err}"
    );
    assert!(
        out.contains("BARE-1 (Merge from container) merged into local main."),
        "got: {out}"
    );
    assert_eq!(
        fs::read_to_string(layout.main_wt.join("shipped.txt")).unwrap(),
        "from container\n"
    );
    assert!(
        !wt_b1.exists(),
        "clean task worktree should be auto-removed"
    );

    let (code, out, err) = invoke_cli(&layout.container, &layout.home, &["cleanup", "--apply"]);
    assert_eq!(
        code, 0,
        "cleanup --apply from bare repository + worktrees root failed: {err}"
    );
    assert!(out.contains("Removed branch task/bare-1"), "got: {out}");
}

#[test]
fn bare_repo_worktrees_root_isolates_worktree_config_under_explicit_safe_bare_repository() {
    let tmp = TempDir::new().unwrap();
    let layout = BareRepoWorktreesLayout::init_tasks(&tmp, "BARE", None, true);

    run_git(
        &layout.bare_git,
        &["config", "extensions.worktreeConfig", "true"],
    );
    fs::write(
        layout.bare_git.join("config.worktree"),
        "[user]\n\tname = Poisoned Worktree\n\temail = poisoned@example.invalid\n[commit]\n\tgpgsign = true\n[gpg]\n\tprogram = /nonexistent-gpg-binary\n",
    )
    .unwrap();

    let mut explicit_env = clean_env(&layout.home);
    explicit_env.git_config_count = Some("1".to_string());
    explicit_env.git_config_entries = vec![(
        Some("safe.bareRepository".to_string()),
        Some("explicit".to_string()),
    )];
    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let mut stdin_cur = std::io::Cursor::new(Vec::<u8>::new());
    let mut ctx = CliContext {
        cwd: layout.container.clone(),
        env: explicit_env,
        sig_env: SignatureEnv {
            fallback_unix_secs: 1_700_000_050,
            ..SignatureEnv::default()
        },
        xdg_config_home: Some(layout.home.join(".config")),
        pi_coding_agent_dir: None,
        stdin: Some(&mut stdin_cur),
        stdin_is_tty: false,
        stdout: &mut out_buf,
        stdout_is_tty: false,
        stdout_columns: 0,
        stderr: &mut err_buf,
        stderr_is_tty: false,
        stderr_columns: 0,
        tmux: None,
        term: Some("xterm-256color".to_string()),
        no_color: None,
        terminal_status_env: None,
        detached_ready_file: None,
    };
    let code = run_cli(
        &[
            "create".to_string(),
            "Isolated explicit".to_string(),
            "--body".to_string(),
            "Works under safe.bareRepository=explicit and ignores config.worktree".to_string(),
        ],
        &mut ctx,
    );
    assert_eq!(
        code,
        0,
        "create with safe.bareRepository=explicit and poisoned config.worktree failed: {}",
        String::from_utf8_lossy(&err_buf)
    );
    let author = run_git(
        &layout.main_wt,
        &["log", "-1", "--format=%an <%ae>", BRANCH],
    );
    assert_eq!(
        author.trim(),
        "Tester <tester@example.invalid>",
        "task commit must use shared config identity, not poisoned config.worktree"
    );
}

#[test]
fn bare_repo_worktrees_root_commit_signing_runs_in_common_dir() {
    let tmp = TempDir::new().unwrap();
    let layout = BareRepoWorktreesLayout::init_tasks(&tmp, "BARE", None, true);

    let pwd_record = tmp.path().join("signer-pwd.txt");
    let fake_gpg = tmp.path().join("fake-gpg.sh");
    write_executable(
        &fake_gpg,
        &format!(
            "#!/bin/sh\nset -e\npwd -P > '{}'\ncat >/dev/null\nprintf '%s\\n' '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 0000000000000000000000000000000000000000' >&2\nprintf '%s\\n' '-----BEGIN PGP SIGNATURE-----' '' 'ZmFrZQ==' '-----END PGP SIGNATURE-----'\n",
            pwd_record.display()
        ),
    );
    run_git(&layout.bare_git, &["config", "commit.gpgsign", "true"]);
    run_git(
        &layout.bare_git,
        &["config", "gpg.program", fake_gpg.to_str().unwrap()],
    );
    let (code, _, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["create", "Signed from container", "--body", "Signed body"],
    );
    assert_eq!(
        code, 0,
        "signed create from bare repository + worktrees root failed: {err}"
    );
    assert_eq!(
        PathBuf::from(fs::read_to_string(&pwd_record).unwrap().trim()),
        fs::canonicalize(&layout.bare_git).unwrap(),
        "commit signer should run in repository common_dir"
    );
    let raw_commit = run_git(&layout.main_wt, &["cat-file", "-p", BRANCH]);
    assert!(
        raw_commit.contains("gpgsig -----BEGIN PGP SIGNATURE-----"),
        "expected signed commit on tasks branch, got:\n{raw_commit}"
    );
}

#[test]
fn bare_repo_worktrees_dot_git_dir_and_subdirs_reject_mutating_commands_and_allow_reads() {
    let tmp = TempDir::new().unwrap();
    let layout = BareRepoWorktreesLayout::init_tasks(&tmp, "BARE", None, true);

    let artifact = tmp.path().join("evidence.txt");
    fs::write(&artifact, b"data\n").unwrap();
    let artifact_arg = artifact.to_str().unwrap();

    let (code, _, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["create", "Archived task", "--body", "Body 1"],
    );
    assert_eq!(code, 0, "create 1 failed: {err}");
    let (code, _, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["store", "1", artifact_arg],
    );
    assert_eq!(code, 0, "store 1 failed: {err}");
    let (code, _, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["close", "1", "--body", "Done"],
    );
    assert_eq!(code, 0, "close 1 failed: {err}");
    let (code, _, err) = invoke_cli(&layout.container, &layout.home, &["archive", "1"]);
    assert_eq!(code, 0, "archive 1 failed: {err}");

    let (code, _, err) = invoke_cli(
        &layout.container,
        &layout.home,
        &["create", "Open task", "--body", "Body 2"],
    );
    assert_eq!(code, 0, "create 2 failed: {err}");

    let head_before = run_git(&layout.main_wt, &["rev-parse", BRANCH]);
    let mutating_invocations: &[&[&str]] = &[
        &["init"],
        &["create", "Should fail", "--body", "Body"],
        &["edit", "2", "--title", "Should fail"],
        &["close", "2", "--body", "Should fail"],
        &["comment", "2", "--body", "Should fail"],
        &["archive", "2"],
        &["unarchive", "1"],
        &["store", "2", artifact_arg],
        &["go", "Should fail"],
        &["run", "2"],
        &["pi", "2"],
        &["merge"],
        &["merge", "2"],
        &["cleanup", "--apply"],
    ];
    for args in mutating_invocations {
        let (code, _, err) = invoke_cli(&layout.bare_git, &layout.home, args);
        assert_eq!(
            code, 1,
            "mutating command {args:?} from inside .git/ must exit 1, stderr: {err}"
        );
        assert!(
            err.contains("run task commands from a worktree or project root"),
            "mutating command {args:?} expected worktree/container guard error, got: {err}"
        );
    }
    assert_eq!(
        run_git(&layout.main_wt, &["rev-parse", BRANCH]),
        head_before
    );

    let (code, out, err) = invoke_cli(&layout.bare_git, &layout.home, &["list"]);
    assert_eq!(code, 0, "list from inside .git/ failed: {err}");
    assert!(out.contains("BARE-2"), "{out}");
    let (code, _, err) = invoke_cli(&layout.bare_git, &layout.home, &["store", "1"]);
    assert_eq!(code, 0, "read-only store from inside .git/ failed: {err}");
    let (code, _, err) = invoke_cli(&layout.bare_git, &layout.home, &["cleanup"]);
    assert_eq!(code, 0, "dry-run cleanup from inside .git/ failed: {err}");

    // Subdirectories inside `.git/` (e.g. `.git/objects`) must also reject mutating commands.
    let (code, _, err) = invoke_cli(
        &layout.bare_git.join("objects"),
        &layout.home,
        &["create", "Should fail in objects", "--body", "Body"],
    );
    assert_eq!(code, 1, "create inside .git/objects must exit 1");
    assert!(
        err.contains("run task commands from a worktree or project root"),
        "got: {err}"
    );
    assert_eq!(
        run_git(&layout.main_wt, &["rev-parse", BRANCH]),
        head_before
    );
}

struct BareContainerFixture {
    _tmp: TempDir,
    home: PathBuf,
    cap_dir: PathBuf,
    container: PathBuf,
    bare_git: PathBuf,
    main_wt: PathBuf,
    path_val: String,
}

impl BareContainerFixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        let cap_dir = tmp.path().join("captures");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&cap_dir).unwrap();

        let layout = BareRepoWorktreesLayout::init_tasks(&tmp, "BARE", None, false);

        write_executable(
            &bin_dir.join("pi"),
            &mock_pi_session_script(&format!(
                r#"{{
  printf 'PWD=%s\n' "$(pwd -P)"
  printf 'WT=%s\n' "$wt"
  printf 'TASKS_ID=%s\n' "${{TASKS_ID:-}}"
}} > "{cap}/task-${{TASKS_NUMBER}}.txt"
cd "$wt"
printf 'bare-work-%s\n' "${{TASKS_NUMBER}}" > "bare-${{TASKS_NUMBER}}.txt"
git add "bare-${{TASKS_NUMBER}}.txt"
git commit -q -m "feat: bare task ${{TASKS_NUMBER}}"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Completed bare task '"${{TASKS_NUMBER}}"'"}}]}}}}'"#,
                cap = cap_dir.display()
            )),
        );

        let path_val = prepend_path(&bin_dir);
        Self {
            _tmp: tmp,
            home: layout.home,
            cap_dir,
            container: layout.container,
            bare_git: layout.bare_git,
            main_wt: layout.main_wt,
            path_val,
        }
    }

    fn run_in(&self, dir: &Path, args: &[&str]) -> (i32, String, String) {
        let mut cmd = tasks_cmd(dir, &self.home);
        cmd.args(args)
            .env("PATH", &self.path_val)
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "safe.bareRepository")
            .env("GIT_CONFIG_VALUE_0", "explicit");
        let out = cmd.output().expect("spawn tasks");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

#[test]
fn tasks_go_foreground_from_bare_repo_worktrees_root() {
    let fx = BareContainerFixture::new();
    let canon_container = fs::canonicalize(&fx.container).unwrap();

    let (code, out, err) = fx.run_in(&fx.container, &["go", "Foreground bare go"]);
    assert_eq!(code, 0, "tasks go failed:\nout={out}\nerr={err}");
    assert!(
        out.contains("BARE-1 (Foreground bare go) merged into local main."),
        "out={out}"
    );
    assert!(fx.container.join("tasks").is_dir());
    assert_eq!(
        fs::read_to_string(fx.main_wt.join("bare-1.txt")).unwrap(),
        "bare-work-1\n"
    );
    let cap1 = fs::read_to_string(fx.cap_dir.join("task-1.txt")).unwrap();
    assert!(
        cap1.contains(&format!("PWD={}\n", canon_container.display())),
        "expected pi cwd to be container root, got:\n{cap1}"
    );
    assert!(
        cap1.contains(&format!(
            "WT={}/.agent-worktrees/bare-1",
            canon_container.display()
        )),
        "expected worktree under container/.agent-worktrees, got:\n{cap1}"
    );
    assert!(
        !fx.container.join(".agent-worktrees/bare-1").exists(),
        "merged task worktree should be auto-removed"
    );
}

#[test]
fn tasks_go_background_from_bare_repo_worktrees_root() {
    let fx = BareContainerFixture::new();
    let mut guard = ProcessGroupGuard::new();

    let (code, out, err) = fx.run_in(&fx.container, &["go", "--background", "Background bare go"]);
    assert_eq!(
        code, 0,
        "tasks go --background failed:\nout={out}\nerr={err}"
    );
    assert!(out.contains("BARE-1: Background bare go"), "out={out}");
    assert!(out.contains("Checkout: "), "out={out}");
    let bg_pid = parse_bg_pid(&out);
    guard.push(bg_pid);
    wait_until(
        Duration::from_secs(15),
        "background bare go worker to finish and merge",
        || !pid_alive(bg_pid) && fx.main_wt.join("bare-1.txt").is_file(),
    );
    assert_eq!(
        fs::read_to_string(fx.main_wt.join("bare-1.txt")).unwrap(),
        "bare-work-1\n"
    );
}

#[test]
fn tasks_run_from_bare_repo_worktrees_root() {
    let fx = BareContainerFixture::new();

    let (code, _, err) = fx.run_in(
        &fx.container,
        &["create", "Run bare task", "--body", "Run it"],
    );
    assert_eq!(code, 0, "tasks create 1 failed: {err}");
    let (code, out, err) = fx.run_in(&fx.container, &["run", "1"]);
    assert_eq!(code, 0, "tasks run 1 failed:\nout={out}\nerr={err}");
    assert!(
        out.contains("BARE-1 (Run bare task) merged into local main."),
        "out={out}"
    );
    assert_eq!(
        fs::read_to_string(fx.main_wt.join("bare-1.txt")).unwrap(),
        "bare-work-1\n"
    );
}

#[test]
fn tasks_go_from_inside_bare_dot_git_fails_closed() {
    let fx = BareContainerFixture::new();

    let (code, _, err) = fx.run_in(&fx.bare_git, &["go", "Blocked inside dot git"]);
    assert_eq!(code, 1, "tasks go inside .git/ must fail");
    assert!(
        err.contains("run task commands from a worktree or project root"),
        "got: {err}"
    );
    let d_env = clean_env(&fx.home);
    let opened_after = open_fail_closed(&fx.main_wt, &d_env, &OpenHooks::default()).unwrap();
    let store_after = TaskStore::open(&opened_after, &d_env).unwrap();
    assert!(
        store_after.read(1).is_err(),
        "rejected tasks go inside .git/ must not create BARE-1"
    );
}
