mod common;

use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{PtyOptions, PtySize, open_pty, pty_stdio_all};

use tasks::cli::workflow::{
    TaskSessionRecord, checkout_use_lock_path, run_lock_path, task_lock_path, write_task_session,
};
use tasks::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use tasks::state::{LockError, StateLock, probe_any_lock_held, probe_lock_held, repo_state_dir};
use tasks::store::TaskStore;
use tempfile::TempDir;

const TASKS_BIN: &str = env!("CARGO_BIN_EXE_tasks");

struct PidGuard(Vec<libc::pid_t>);

impl Drop for PidGuard {
    fn drop(&mut self) {
        for &pid in &self.0 {
            if pid > 1 {
                // SAFETY: `pid > 1` was recorded from a process spawned by
                // this test, and `kill` takes no pointer arguments; cleaning up
                // both `-pid` and `pid` prevents leaked background helpers on
                // test failure.
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGKILL);
                    let _ = libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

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
        .expect("git failed to spawn");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn clean_env(home: &Path) -> DiscoveryEnv {
    DiscoveryEnv {
        home: Some(home.to_path_buf()),
        git_config_nosystem: true,
        ..Default::default()
    }
}

fn write_executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, desc: &str, mut pred: F) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out after {timeout:?} waiting for {desc}");
}

fn read_pid_file(path: &Path) -> libc::pid_t {
    wait_until(
        Duration::from_secs(10),
        &format!("pid file {}", path.display()),
        || {
            fs::read_to_string(path)
                .ok()
                .and_then(|s| s.trim().parse::<libc::pid_t>().ok())
                .is_some_and(|p| p > 1)
        },
    );
    fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse::<libc::pid_t>()
        .unwrap()
}

fn pid_alive(pid: libc::pid_t) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: `pid > 1` and signal `0` probes process existence without
    // delivering a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

struct TestRepo {
    tmp: TempDir,
    repo_dir: PathBuf,
    bin_dir: PathBuf,
    xdg_dir: PathBuf,
    no_gitconfig: PathBuf,
}

impl TestRepo {
    fn new(prefix: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), "# demo\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "initial"]);

        let bin_dir = tmp.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let xdg_dir = tmp.path().join("xdg");
        fs::create_dir(&xdg_dir).unwrap();
        let no_gitconfig = tmp.path().join("empty.gitconfig");
        fs::write(&no_gitconfig, "").unwrap();

        let env = Self {
            repo_dir: fs::canonicalize(&repo_dir).unwrap(),
            tmp,
            bin_dir,
            xdg_dir,
            no_gitconfig,
        };
        let d_env = tasks::discovery::DiscoveryEnv {
            home: Some(env.tmp.path().to_path_buf()),
            ..tasks::discovery::DiscoveryEnv::default()
        };
        let opened = tasks::discovery::open_fail_closed(
            &env.repo_dir,
            &d_env,
            &tasks::discovery::OpenHooks::default(),
        )
        .unwrap();
        let sig_env = tasks::transactions::SignatureEnv {
            author_name: Some("Tester".to_string()),
            author_email: Some("tester@example.invalid".to_string()),
            committer_name: Some("Tester".to_string()),
            committer_email: Some("tester@example.invalid".to_string()),
            fallback_unix_secs: 1_700_000_000,
            ..Default::default()
        };
        tasks::store::TaskStore::init(&opened, &d_env, prefix, None, &sig_env, true).unwrap();
        drop(opened);
        let info_dir = env.repo_dir.join(".git/info");
        fs::create_dir_all(&info_dir).unwrap();
        fs::write(info_dir.join("exclude"), "/tasks/\n/.agent-worktrees/\n").unwrap();
        env
    }

    fn install_mock_pi(&self, script: &str) {
        write_executable(&self.bin_dir.join("pi"), script);
    }

    fn path_env(&self) -> String {
        let orig = std::env::var("PATH").unwrap_or_default();
        format!("{}:{orig}", self.bin_dir.display())
    }

    fn base_cmd(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(TASKS_BIN);
        cmd.args(args)
            .current_dir(&self.repo_dir)
            .env("HOME", self.tmp.path())
            .env("XDG_CONFIG_HOME", &self.xdg_dir)
            .env("PATH", self.path_env())
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.no_gitconfig)
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("TASKS_TERMINAL_STATUS")
            .env_remove("TMUX")
            .env_remove("NO_COLOR")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    fn run_tasks(&self, args: &[&str], extra_env: &[(&str, &str)]) -> (i32, String, String) {
        let out = self
            .base_cmd(args, extra_env)
            .stdin(Stdio::null())
            .output()
            .expect("spawn tasks");
        (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn run_tasks_in_pty(&self, args: &[&str], extra_env: &[(&str, &str)]) -> (i32, String) {
        let (mut master, slave) = open_pty(PtyOptions {
            size: Some(PtySize {
                rows: 24,
                cols: 120,
            }),
            disable_onlcr: true,
        });
        let (slave_in, slave_out, slave_err) = pty_stdio_all(slave);

        let mut cmd = self.base_cmd(args, extra_env);
        cmd.env("TERM", "xterm-256color")
            .stdin(slave_in)
            .stdout(slave_out)
            .stderr(slave_err);
        let mut child = cmd.spawn().expect("spawn tasks in pty");
        drop(cmd);

        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = master.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        });
        let status = child.wait().expect("wait pty child");
        let output = reader.join().unwrap();
        (status.code().unwrap_or(1), output)
    }

    fn create_task(&self, title: &str, body: &str) {
        let (code, _, err) = self.run_tasks(&["create", title, "--body", body], &[]);
        assert_eq!(code, 0, "create task failed: {err}");
    }

    fn state_dir(&self) -> PathBuf {
        let env = clean_env(self.tmp.path());
        let opened = open_fail_closed(&self.repo_dir, &env, &OpenHooks::default()).unwrap();
        repo_state_dir(&opened.common_dir)
    }

    fn task_status(&self, number: usize) -> String {
        let env = clean_env(self.tmp.path());
        let opened = open_fail_closed(&self.repo_dir, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        store.read(number).unwrap().status
    }
}

#[test]
fn test_state_dir_uses_common_dir_tasks_and_rejects_symlink_and_file() {
    let repo = TestRepo::new("DEMO");
    repo.create_task("First task", "requirements");

    let state_dir = repo.state_dir();
    assert_eq!(state_dir, repo.repo_dir.join(".git/tasks"));
    assert!(
        fs::symlink_metadata(&state_dir)
            .unwrap()
            .file_type()
            .is_dir(),
        "expected real directory at <common_dir>/tasks"
    );
    assert!(
        !repo.repo_dir.join(".git/tasks-state").exists(),
        "legacy <common_dir>/tasks-state must not be created"
    );
    assert_eq!(
        fs::symlink_metadata(&state_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    // Install mock pi so `tasks run` reaches lock acquisition rather than failing on missing pi.
    repo.install_mock_pi("#!/bin/sh\nexit 0\n");

    // Replace `<common_dir>/tasks` with a symlink pointing to an external directory.
    fs::remove_dir_all(&state_dir).unwrap();
    let outside = repo.tmp.path().join("outside-target");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &state_dir).unwrap();

    for args in [
        &["create", "Blocked by symlink", "--body", "body"][..],
        &["edit", "1", "--title", "Should fail"][..],
        &["close", "1", "--body", "done"][..],
        &["archive", "1"][..],
        &["run", "1"][..],
        &["merge", "1"][..],
        &["sh", "1", "--", "/bin/sh", "-c", "exit 0"][..],
    ] {
        let (code, _, err) = repo.run_tasks(args, &[]);
        assert_ne!(code, 0, "{args:?} must fail when .git/tasks is a symlink");
        assert!(
            err.contains("task state must be a real directory"),
            "{args:?} stderr = {err:?}, want 'task state must be a real directory'"
        );
    }
    assert!(
        fs::read_dir(&outside).unwrap().next().is_none(),
        "symlink target directory must remain completely empty"
    );

    // Replace symlink with a regular file and verify fail-closed rejection too.
    fs::remove_file(&state_dir).unwrap();
    fs::write(&state_dir, b"not-a-dir").unwrap();
    for args in [
        &["create", "Blocked by file", "--body", "body"][..],
        &["edit", "1", "--title", "Should fail"][..],
        &["run", "1"][..],
    ] {
        let (code, _, err) = repo.run_tasks(args, &[]);
        assert_ne!(
            code, 0,
            "{args:?} must fail when .git/tasks is a regular file"
        );
        assert!(
            err.contains("task state must be a real directory"),
            "{args:?} stderr = {err:?}, want 'task state must be a real directory'"
        );
    }
}

#[test]
fn test_task_lock_prefix_naming_run_collision_guard_and_busy_diagnostics() {
    // 1. Standard prefix (`DEMO`) uses `demo-<N>.lock` and Go busy diagnostics.
    let demo = TestRepo::new("DEMO");
    demo.create_task("Lock diag task", "requirements");
    demo.install_mock_pi("#!/bin/sh\nexit 0\n");

    let state_dir = demo.state_dir();
    let demo_lock_path = task_lock_path(&state_dir, "DEMO", 1);
    assert_eq!(demo_lock_path, state_dir.join("demo-1.lock"));

    let held = StateLock::try_exclusive(&demo_lock_path).unwrap();

    // Without saved checkout in claim-1.json:
    for args in [
        &["edit", "1", "--title", "New"][..],
        &["close", "1", "--body", "done"][..],
        &["archive", "1"][..],
        &["merge", "1"][..],
        &["run", "1"][..],
    ] {
        let (code, _, err) = demo.run_tasks(args, &[]);
        assert_eq!(code, 1, "{args:?} should fail while demo-1.lock is held");
        assert!(
            err.contains("DEMO-1 already has a running agent or task operation"),
            "{args:?} stderr = {err:?}"
        );
        assert!(
            !err.contains("task 1 is locked"),
            "{args:?} must not use legacy wording: {err:?}"
        );
    }

    // With saved checkout in claim-1.json: appends `: <worktree>`.
    let fake_wt = "/tmp/demo-1-saved-checkout";
    write_task_session(
        &state_dir,
        1,
        &TaskSessionRecord {
            worktree: fake_wt.to_string(),
            branch: "refs/heads/task/demo-1".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    for args in [
        &["edit", "1", "--title", "New"][..],
        &["archive", "1"][..],
        &["run", "1"][..],
    ] {
        let (code, _, err) = demo.run_tasks(args, &[]);
        assert_eq!(code, 1);
        assert!(
            err.contains(&format!(
                "DEMO-1 already has a running agent or task operation: {fake_wt}"
            )),
            "{args:?} stderr = {err:?}"
        );
    }
    drop(held);

    // 2. Prefix `RUN` uses `task-run-<N>.lock` so it never collides with `run-<N>.lock`.
    let run_repo = TestRepo::new("RUN");
    run_repo.create_task("Prefix collision guard", "requirements");
    let run_state = run_repo.state_dir();
    let op_lock = task_lock_path(&run_state, "RUN", 1);
    let live_lock = run_lock_path(&run_state, 1);
    assert_eq!(op_lock, run_state.join("task-run-1.lock"));
    assert_eq!(live_lock, run_state.join("run-1.lock"));

    let observed_locks = run_repo.tmp.path().join("observed.txt");
    run_repo.install_mock_pi(&format!(
        r#"#!/bin/sh
set -eu
SESSION=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) SESSION="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
WT=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$SESSION")
[ -f "{op}" ] && echo "op_exists=1" >> "{obs}"
[ -f "{live}" ] && echo "live_exists=1" >> "{obs}"
cd "$WT"
echo "implemented" > run-1.txt
git add run-1.txt
git commit -q -m "feat: implement RUN-1"
echo '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Implemented RUN-1."}}]}}}}'
"#,
        op = op_lock.display(),
        live = live_lock.display(),
        obs = observed_locks.display(),
    ));

    // Holding `task-run-1.lock` blocks `tasks run 1` with `RUN-1` busy diagnostic.
    let busy_run = StateLock::try_exclusive(&op_lock).unwrap();
    let (code, _, err) = run_repo.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 1);
    assert!(
        err.contains("RUN-1 already has a running agent or task operation"),
        "stderr = {err:?}"
    );
    drop(busy_run);

    // Releasing `task-run-1.lock` lets `tasks run 1` acquire BOTH `task-run-1.lock`
    // and `run-1.lock` without self-deadlock, complete, and merge cleanly.
    let (code, _, err) = run_repo.run_tasks(&["run", "1"], &[]);
    assert_eq!(code, 0, "tasks run 1 on RUN-prefixed repo failed: {err}");
    assert_eq!(run_repo.task_status(1), "merged");
    let obs = fs::read_to_string(&observed_locks).unwrap();
    assert!(obs.contains("op_exists=1") && obs.contains("live_exists=1"));

    // Both locks are cleanly released after normal exit.
    assert!(!probe_lock_held(&op_lock).unwrap());
    assert!(!probe_lock_held(&live_lock).unwrap());
}

#[test]
fn test_lock_lending_across_sigkill_and_background_grandchildren() {
    let repo = TestRepo::new("LEND");
    repo.create_task("SIGKILL run launcher", "requirements");
    repo.create_task("Background grandchild run", "requirements");
    repo.create_task("Background grandchild pi", "requirements");
    repo.create_task("Shell lending", "requirements");

    let state_dir = repo.state_dir();
    let mut guard = PidGuard(Vec::new());

    // Case 1: `tasks run 1` launcher killed with SIGKILL while mock `pi` is running.
    let pi1_pid_file = repo.tmp.path().join("pi1.pid");
    let pi1_gate = repo.tmp.path().join("pi1.gate");
    repo.install_mock_pi(&format!(
        "#!/bin/sh\necho $$ > \"{}\"\nwhile [ ! -f \"{}\" ]; do sleep 0.02; done\nexit 0\n",
        pi1_pid_file.display(),
        pi1_gate.display(),
    ));
    let mut launcher = repo
        .base_cmd(&["run", "1"], &[])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tasks run 1");
    let launcher_pid = launcher.id() as libc::pid_t;
    guard.0.push(launcher_pid);

    let pi1_pid = read_pid_file(&pi1_pid_file);
    guard.0.push(pi1_pid);

    let tlock1 = task_lock_path(&state_dir, "LEND", 1);
    let rlock1 = run_lock_path(&state_dir, 1);
    assert!(probe_lock_held(&tlock1).unwrap());
    assert!(probe_lock_held(&rlock1).unwrap());

    // Kill launcher with SIGKILL and reap it.
    // SAFETY: `launcher` is our direct unreaped child (`launcher.wait()` runs
    // on the next line), so `launcher_pid` cannot have been reused.
    unsafe {
        let _ = libc::kill(launcher_pid, libc::SIGKILL);
    }
    let _ = launcher.wait();

    // Both exclusive locks MUST remain held by the surviving mock `pi`!
    assert!(
        matches!(StateLock::try_exclusive(&tlock1), Err(LockError::Busy)),
        "task lock lost after launcher SIGKILL"
    );
    assert!(
        matches!(StateLock::try_exclusive(&rlock1), Err(LockError::Busy)),
        "run lock lost after launcher SIGKILL"
    );

    fs::write(&pi1_gate, b"done").unwrap();
    wait_until(Duration::from_secs(10), "mock pi 1 to exit", || {
        !pid_alive(pi1_pid)
    });
    wait_until(Duration::from_secs(5), "task 1 locks to release", || {
        !probe_lock_held(&tlock1).unwrap() && !probe_lock_held(&rlock1).unwrap()
    });

    // Case 2: `tasks run 2` where mock `pi` spawns a backgrounded grandchild and exits 0.
    let bg2_pid_file = repo.tmp.path().join("bg2.pid");
    repo.install_mock_pi(&format!(
        "#!/bin/sh\nsleep 60 </dev/null >/dev/null 2>&1 &\nprintf '%s\\n' \"$!\" > \"{}\"\nexit 0\n",
        bg2_pid_file.display(),
    ));
    let (code2, _, err2) = repo.run_tasks(&["run", "2"], &[]);
    assert_eq!(code2, 1, "tasks run 2 should fail when grandchild survives");
    assert!(
        err2.contains("process group still has running tools"),
        "expected process-group diagnostic, got: {err2:?}"
    );
    let bg2_pid = read_pid_file(&bg2_pid_file);
    guard.0.push(bg2_pid);

    let tlock2 = task_lock_path(&state_dir, "LEND", 2);
    let rlock2 = run_lock_path(&state_dir, 2);
    assert!(
        matches!(StateLock::try_exclusive(&tlock2), Err(LockError::Busy)),
        "task lock must stay held by surviving run grandchild"
    );
    assert!(
        matches!(StateLock::try_exclusive(&rlock2), Err(LockError::Busy)),
        "run lock must stay held by surviving run grandchild"
    );
    // SAFETY: `bg2_pid` was just recorded by this test's `sleep 60` grandchild
    // and is confirmed alive holding `tlock2`/`rlock2`.
    unsafe {
        let _ = libc::kill(bg2_pid, libc::SIGKILL);
    }
    wait_until(Duration::from_secs(5), "bg2 locks to release", || {
        !probe_lock_held(&tlock2).unwrap() && !probe_lock_held(&rlock2).unwrap()
    });

    // Case 3: `tasks pi 3` where interactive mock `pi` spawns a backgrounded grandchild and exits 0.
    let bg3_pid_file = repo.tmp.path().join("bg3.pid");
    repo.install_mock_pi(&format!(
        "#!/bin/sh\nsleep 60 </dev/null >/dev/null 2>&1 &\nprintf '%s\\n' \"$!\" > \"{}\"\nexit 0\n",
        bg3_pid_file.display(),
    ));
    let (code3, pty_out3) = repo.run_tasks_in_pty(&["pi", "3"], &[]);
    assert_eq!(
        code3, 1,
        "tasks pi 3 without commits should exit 1: {pty_out3}"
    );
    let bg3_pid = read_pid_file(&bg3_pid_file);
    guard.0.push(bg3_pid);

    let tlock3 = task_lock_path(&state_dir, "LEND", 3);
    let rlock3 = run_lock_path(&state_dir, 3);
    assert!(
        matches!(StateLock::try_exclusive(&tlock3), Err(LockError::Busy)),
        "task lock must stay held by surviving interactive pi grandchild"
    );
    assert!(
        matches!(StateLock::try_exclusive(&rlock3), Err(LockError::Busy)),
        "run lock must stay held by surviving interactive pi grandchild"
    );
    // SAFETY: `bg3_pid` was just recorded by this test's `sleep 60` grandchild
    // and is confirmed alive holding `tlock3`/`rlock3`.
    unsafe {
        let _ = libc::kill(bg3_pid, libc::SIGKILL);
    }
    wait_until(Duration::from_secs(5), "bg3 locks to release", || {
        !probe_lock_held(&tlock3).unwrap() && !probe_lock_held(&rlock3).unwrap()
    });

    // Case 4: `tasks sh 4` launcher SIGKILL and backgrounded grandchild preserve shared lease.
    repo.install_mock_pi(
        r#"#!/bin/sh
set -eu
SESSION=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session) SESSION="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
WT=$(sed -n '1s/.*"cwd":"\([^"]*\)".*/\1/p' "$SESSION")
cd "$WT"
echo "ready" > lend-4.txt
git add lend-4.txt
git commit -q -m "feat: create checkout for LEND-4"
echo '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}'
"#,
    );
    let (code4, _, err4) = repo.run_tasks(&["run", "4", "--no-merge"], &[]);
    assert_eq!(code4, 0, "prepare LEND-4 checkout failed: {err4}");

    let lease4 = checkout_use_lock_path(&state_dir, "LEND-4");
    let sh_pid_file = repo.tmp.path().join("sh4.pid");
    let sh_gate = repo.tmp.path().join("sh4.gate");
    let sh_script = format!(
        "echo $$ > \"{}\"; while [ ! -f \"{}\" ]; do sleep 0.02; done",
        sh_pid_file.display(),
        sh_gate.display()
    );
    let mut sh_launcher = repo
        .base_cmd(&["sh", "4", "--", "/bin/sh", "-c", &sh_script], &[])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn tasks sh 4");
    let sh_launcher_pid = sh_launcher.id() as libc::pid_t;
    guard.0.push(sh_launcher_pid);

    let sh_child_pid = read_pid_file(&sh_pid_file);
    guard.0.push(sh_child_pid);

    // SIGKILL the `tasks sh` launcher and reap it.
    // SAFETY: `sh_launcher` is our direct unreaped child (`sh_launcher.wait()`
    // runs on the next line), so `sh_launcher_pid` cannot have been reused.
    unsafe {
        let _ = libc::kill(sh_launcher_pid, libc::SIGKILL);
    }
    let _ = sh_launcher.wait();

    // Shared checkout-use lock stays held (exclusive fails Busy, concurrent shared succeeds).
    assert!(
        matches!(StateLock::try_exclusive(&lease4), Err(LockError::Busy)),
        "checkout-use lease lost after tasks sh launcher SIGKILL"
    );
    assert!(probe_any_lock_held(&lease4).unwrap());
    let shared_ok = StateLock::try_shared(&lease4).unwrap();
    drop(shared_ok);

    fs::write(&sh_gate, b"done").unwrap();
    wait_until(Duration::from_secs(10), "tasks sh child to exit", || {
        !pid_alive(sh_child_pid)
    });
    wait_until(Duration::from_secs(5), "lease4 to release", || {
        !probe_any_lock_held(&lease4).unwrap()
    });

    // Also verify `tasks sh 4` backgrounded grandchild retains the shared lease after exit.
    let sh_bg_pid_file = repo.tmp.path().join("sh4-bg.pid");
    let sh_bg_script = format!(
        "sleep 60 </dev/null >/dev/null 2>&1 & printf '%s\\n' \"$!\" > \"{}\"",
        sh_bg_pid_file.display()
    );
    let (sh_bg_code, _, sh_bg_err) =
        repo.run_tasks(&["sh", "4", "--", "/bin/sh", "-c", &sh_bg_script], &[]);
    assert_eq!(sh_bg_code, 0, "tasks sh 4 bg failed: {sh_bg_err}");
    let sh_bg_pid = read_pid_file(&sh_bg_pid_file);
    guard.0.push(sh_bg_pid);

    assert!(
        matches!(StateLock::try_exclusive(&lease4), Err(LockError::Busy)),
        "checkout-use lease must remain held by surviving tasks sh grandchild"
    );
    // SAFETY: `sh_bg_pid` was just recorded by this test's `sleep 60`
    // grandchild and is confirmed alive holding `lease4`.
    unsafe {
        let _ = libc::kill(sh_bg_pid, libc::SIGKILL);
    }
    wait_until(
        Duration::from_secs(5),
        "lease4 to release after grandchild kill",
        || !probe_any_lock_held(&lease4).unwrap(),
    );
}
