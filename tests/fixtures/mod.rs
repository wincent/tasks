#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::common::{PtyOptions, PtySize, open_pty, pty_stdio_all};
pub use crate::common::{read_pid_file, wait_until, write_executable};
use tasks::cli::{CliContext, run_cli};
use tasks::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use tasks::state::repo_state_dir;
use tasks::store::TaskStore;
use tasks::transactions::SignatureEnv;
use tempfile::TempDir;

pub const TASKS_BIN: &str = env!("CARGO_BIN_EXE_tasks");

const SCRUBBED_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_SYSTEM",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_DATE",
    "VISUAL",
    "EDITOR",
    "TMUX",
    "NO_COLOR",
    "TASKS_TERMINAL_STATUS",
    "PI_CODING_AGENT_DIR",
];

/// Apply canonical ADR-0011 host-environment isolation to a subprocess command.
///
/// Unconditionally sets `HOME`, `XDG_CONFIG_HOME`, `GIT_CONFIG_NOSYSTEM=1`,
/// `GIT_CONFIG_GLOBAL=/dev/null`, and default test Git author/committer
/// identities, and strips host Git/terminal/launcher variables before any
/// test-specific overrides are applied.
fn scrub_isolated_env(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.invalid");
    for var in SCRUBBED_ENV_VARS {
        cmd.env_remove(var);
    }
}

/// Build an arbitrary command (such as `sh` or `bash` wrappers invoking
/// `tasks`) with canonical host-environment isolation.
pub fn isolated_cmd(program: impl AsRef<OsStr>, cwd: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd);
    scrub_isolated_env(&mut cmd, home);
    cmd
}

/// Build an isolated `git` command in `dir` using `home` for `HOME`/`XDG_CONFIG_HOME`.
pub fn git_cmd(dir: &Path, home: &Path) -> Command {
    isolated_cmd("git", dir, home)
}

/// Build an isolated `tasks` binary command in `cwd` using `home` for
/// `HOME`/`XDG_CONFIG_HOME`.
pub fn tasks_cmd(cwd: &Path, home: &Path) -> Command {
    isolated_cmd(TASKS_BIN, cwd, home)
}

/// Run `git` in `dir` with full host-environment isolation and optional
/// test-specific environment overrides, returning stdout on success.
pub fn run_git_env(dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> String {
    let home = TempDir::new().expect("create isolated git home");
    let mut cmd = git_cmd(dir, home.path());
    cmd.args(args);
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Run `git` in `dir` with full host-environment isolation, returning stdout.
pub fn run_git(dir: &Path, args: &[&str]) -> String {
    run_git_env(dir, args, &[])
}

/// Run `git` in `dir` with piped stdin and full host-environment isolation,
/// returning stdout on success.
pub fn run_git_stdin(dir: &Path, args: &[&str], stdin_bytes: &[u8]) -> String {
    let home = TempDir::new().expect("create isolated git home");
    let mut child = git_cmd(dir, home.path())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git");
    child
        .stdin
        .as_mut()
        .expect("git stdin pipe")
        .write_all(stdin_bytes)
        .expect("write git stdin");
    let out = child.wait_with_output().expect("wait git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Construct an isolated [`DiscoveryEnv`] rooted at `home`.
pub fn clean_env(home: &Path) -> DiscoveryEnv {
    DiscoveryEnv {
        home: Some(home.to_path_buf()),
        xdg_config_home: Some(home.join(".config")),
        git_config_nosystem: true,
        git_config_global: Some(PathBuf::from("/dev/null")),
        ..DiscoveryEnv::default()
    }
}

/// Construct an isolated [`DiscoveryEnv`] with no home directory.
pub fn clean_env_minimal() -> DiscoveryEnv {
    DiscoveryEnv {
        git_config_nosystem: true,
        git_config_global: Some(PathBuf::from("/dev/null")),
        ..DiscoveryEnv::default()
    }
}

/// Construct an isolated [`DiscoveryEnv`] populated with counted
/// `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_*` / `GIT_CONFIG_VALUE_*` entries.
pub fn env_with_counted(pairs: &[(&str, &str)]) -> DiscoveryEnv {
    let mut env = clean_env_minimal();
    env.git_config_count = Some(pairs.len().to_string());
    env.git_config_entries = pairs
        .iter()
        .map(|(k, v)| (Some((*k).to_string()), Some((*v).to_string())))
        .collect();
    env
}

/// Initialize an empty Git repository (bare or non-bare) on branch `main`.
pub fn init_git_repo(dir: &Path, bare: bool) {
    fs::create_dir_all(dir).unwrap();
    if bare {
        run_git(dir, &["init", "--bare", "-b", "main"]);
    } else {
        run_git(dir, &["init", "-b", "main"]);
    }
}

/// Write `files` into `dir`, stage everything, commit with `msg`, and return
/// the resulting `HEAD` commit ID.
pub fn commit_files(dir: &Path, files: &[(&str, &str)], msg: &str) -> gix::ObjectId {
    for (rel, content) in files {
        let p = dir.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
    }
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "--allow-empty", "-m", msg]);
    gix::ObjectId::from_hex(run_git(dir, &["rev-parse", "HEAD"]).trim().as_bytes()).unwrap()
}

/// Write a commit directly via `gix` plumbing without touching the worktree or
/// index (useful for seeding commits with filters or encodings).
pub fn commit_tree_plumbing(
    dir: &Path,
    parent: Option<gix::ObjectId>,
    files: &[(&str, &str)],
    msg: &str,
) -> gix::ObjectId {
    let repo = gix::open(dir).unwrap();
    let base_tree = match parent {
        Some(p) => repo.find_commit(p).unwrap().tree_id().unwrap().detach(),
        None => gix::ObjectId::empty_tree(repo.object_hash()),
    };
    let mut editor = repo.edit_tree(base_tree).unwrap();
    for (rel, content) in files {
        let blob_id = repo.write_blob(content.as_bytes()).unwrap().detach();
        editor
            .upsert(*rel, gix::objs::tree::EntryKind::Blob, blob_id)
            .unwrap();
    }
    let tree_id = editor.write().unwrap().detach();
    let parents: Vec<gix::ObjectId> = parent.into_iter().collect();
    let sig = gix::actor::Signature {
        name: "Test".into(),
        email: "test@example.invalid".into(),
        time: gix::date::Time::new(1_700_000_000, 0),
    };
    let commit = gix::objs::Commit {
        tree: tree_id,
        parents: parents.into(),
        author: sig.clone(),
        committer: sig,
        encoding: None,
        message: msg.into(),
        extra_headers: Vec::new(),
    };
    repo.write_object(commit).unwrap().detach()
}

/// Open a repository at `dir` with [`clean_env_minimal`] and default hooks.
pub fn open_default(dir: &Path) -> OpenedRepository {
    open_fail_closed(dir, &clean_env_minimal(), &OpenHooks::default()).unwrap()
}

/// Snapshot of path metadata/content for proving zero mutations and zero object
/// freshening on refused operations.
#[derive(Debug, PartialEq, Eq)]
pub struct EntryMeta {
    pub kind: u8,
    pub size: u64,
    pub mtime_s: i64,
    pub mtime_ns: i64,
    pub bytes: Vec<u8>,
}

/// Recursively snapshot every directory, symlink, and regular file under `roots`.
pub fn snapshot_tree(roots: &[&Path]) -> BTreeMap<PathBuf, EntryMeta> {
    let mut map = BTreeMap::new();
    for root in roots {
        walk_snapshot(root, &mut map);
    }
    map
}

fn walk_snapshot(cur: &Path, map: &mut BTreeMap<PathBuf, EntryMeta>) {
    let Ok(rd) = fs::read_dir(cur) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        let meta = fs::symlink_metadata(&p).unwrap();
        let ft = meta.file_type();
        if ft.is_dir() {
            map.insert(
                p.clone(),
                EntryMeta {
                    kind: 1,
                    size: 0,
                    mtime_s: 0,
                    mtime_ns: 0,
                    bytes: Vec::new(),
                },
            );
            walk_snapshot(&p, map);
        } else if ft.is_symlink() {
            let link = fs::read_link(&p).unwrap();
            map.insert(
                p.clone(),
                EntryMeta {
                    kind: 2,
                    size: meta.len(),
                    mtime_s: meta.mtime(),
                    mtime_ns: meta.mtime_nsec(),
                    bytes: link.to_string_lossy().as_bytes().to_vec(),
                },
            );
        } else if ft.is_file() {
            let bytes = fs::read(&p).unwrap();
            map.insert(
                p.clone(),
                EntryMeta {
                    kind: 3,
                    size: meta.len(),
                    mtime_s: meta.mtime(),
                    mtime_ns: meta.mtime_nsec(),
                    bytes,
                },
            );
        }
    }
}

/// Commit a minimal active task Markdown record directly into the repository's
/// `TaskStore`.
pub fn create_task_record(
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

/// Construct a deterministic test [`SignatureEnv`] with fallback timestamp
/// `1_700_000_000`.
pub fn test_sig_env() -> SignatureEnv {
    sig_env_at(1_700_000_000)
}

/// Construct a deterministic test [`SignatureEnv`] with a custom fallback
/// timestamp.
pub fn sig_env_at(unix_secs: i64) -> SignatureEnv {
    SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.invalid".to_string()),
        author_date: None,
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.invalid".to_string()),
        committer_date: None,
        fallback_unix_secs: unix_secs,
    }
}

/// Construct a deterministic test [`SignatureEnv`] with explicit UTC author
/// and committer dates.
fn dated_sig_env(unix_secs: i64) -> SignatureEnv {
    let date = format!("{unix_secs} +0000");
    SignatureEnv {
        author_name: Some("Tester".to_string()),
        author_email: Some("tester@example.invalid".to_string()),
        author_date: Some(date.clone()),
        committer_name: Some("Tester".to_string()),
        committer_email: Some("tester@example.invalid".to_string()),
        committer_date: Some(date),
        fallback_unix_secs: unix_secs,
    }
}

/// Options for in-process CLI invocation via [`invoke_cli_with`].
#[derive(Clone, Copy)]
pub struct CliOpts<'a> {
    pub home: Option<&'a Path>,
    pub xdg: Option<&'a Path>,
    pub sig_env_unix_secs: i64,
    pub explicit_dates: bool,
    pub stdin_is_tty: bool,
    pub stdout_is_tty: bool,
    pub stderr_is_tty: bool,
    pub stdout_columns: usize,
    pub stderr_columns: usize,
    pub tmux: Option<&'a str>,
    pub term: Option<&'a str>,
    pub no_color: Option<&'a str>,
    pub terminal_status_env: Option<&'a str>,
    pub stdin_data: Option<&'a [u8]>,
}

impl<'a> CliOpts<'a> {
    pub fn piped(home: &'a Path) -> Self {
        Self {
            home: Some(home),
            xdg: None,
            sig_env_unix_secs: 1_700_000_000,
            explicit_dates: false,
            stdin_is_tty: false,
            stdout_is_tty: false,
            stderr_is_tty: false,
            stdout_columns: 0,
            stderr_columns: 0,
            tmux: None,
            term: Some("xterm-256color"),
            no_color: None,
            terminal_status_env: None,
            stdin_data: None,
        }
    }

    pub fn styled_tty(home: &'a Path, cols: usize) -> Self {
        Self {
            stdin_is_tty: true,
            stdout_is_tty: true,
            stderr_is_tty: true,
            stdout_columns: cols,
            stderr_columns: cols,
            ..Self::piped(home)
        }
    }
}

/// Invoke `tasks::cli::run_cli` in-process with isolated environment and
/// customizable [`CliOpts`].
pub fn invoke_cli_with(cwd: &Path, args: &[&str], opts: CliOpts<'_>) -> (i32, String, String) {
    let argv: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut stdin_cursor = opts.stdin_data.map(Cursor::new);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let env = match opts.home {
        Some(home) => clean_env(home),
        None => clean_env_minimal(),
    };
    let sig_env = if opts.explicit_dates {
        dated_sig_env(opts.sig_env_unix_secs)
    } else {
        sig_env_at(opts.sig_env_unix_secs)
    };
    let mut ctx = CliContext {
        cwd: cwd.to_path_buf(),
        env,
        sig_env,
        xdg_config_home: opts.xdg.map(Path::to_path_buf),
        stdin_is_tty: opts.stdin_is_tty,
        stdout_is_tty: opts.stdout_is_tty,
        stderr_is_tty: opts.stderr_is_tty,
        stdout_columns: opts.stdout_columns,
        stderr_columns: opts.stderr_columns,
        tmux: opts.tmux.map(str::to_owned),
        term: opts.term.map(str::to_owned),
        no_color: opts.no_color.map(str::to_owned),
        terminal_status_env: opts.terminal_status_env.map(str::to_owned),
        stdin: stdin_cursor.as_mut().map(|c| c as &mut dyn Read),
        stdout: &mut stdout,
        stderr: &mut stderr,
        detached_ready_file: None,
    };
    let code = run_cli(&argv, &mut ctx);
    (
        code,
        String::from_utf8_lossy(&stdout).into_owned(),
        String::from_utf8_lossy(&stderr).into_owned(),
    )
}

/// Invoke `tasks::cli::run_cli` in-process in non-TTY piped mode.
pub fn invoke_cli(cwd: &Path, home: &Path, args: &[&str]) -> (i32, String, String) {
    invoke_cli_with(cwd, args, CliOpts::piped(home))
}

/// Initialize a fresh Git repository on `main` with an initial commit and an
/// initialized `TaskStore`, returning `(canonical_repo_dir, canonical_home)`.
pub fn init_tasks_repo_with(
    tmp: &TempDir,
    prefix: &str,
    default_branch: Option<&str>,
    checkout_tasks: bool,
) -> (PathBuf, PathBuf) {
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
    run_git(&repo_dir, &["commit", "-m", "initial"]);

    let repo_dir = fs::canonicalize(&repo_dir).unwrap();
    let home = fs::canonicalize(&home).unwrap();
    let env = clean_env(&home);
    let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
    TaskStore::init(
        &opened,
        &env,
        prefix,
        default_branch,
        &test_sig_env(),
        checkout_tasks,
    )
    .unwrap();
    (repo_dir, home)
}

/// Initialize a fresh Git repository with a checked-out `tasks/` store.
pub fn init_tasks_repo(tmp: &TempDir, prefix: &str) -> (PathBuf, PathBuf) {
    init_tasks_repo_with(tmp, prefix, None, true)
}

/// Parse all `PID: <pid>` lines emitted by background `tasks run` output.
pub fn parse_bg_pids(stdout: &str) -> Vec<libc::pid_t> {
    stdout
        .lines()
        .filter_map(|line| line.strip_prefix("PID: "))
        .map(|raw| {
            raw.trim()
                .parse::<libc::pid_t>()
                .unwrap_or_else(|e| panic!("invalid PID line in {stdout:?}: {e}"))
        })
        .collect()
}

/// Parse the first `PID: <pid>` line emitted by background `tasks run` output.
pub fn parse_bg_pid(stdout: &str) -> libc::pid_t {
    let pids = parse_bg_pids(stdout);
    assert!(
        !pids.is_empty(),
        "missing 'PID: <num>' line in stdout: {stdout:?}"
    );
    pids[0]
}

/// Shared isolated repository + mock `pi` launcher test harness.
pub struct TestEnv {
    pub tmp: TempDir,
    pub repo_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub xdg_dir: PathBuf,
}

impl TestEnv {
    pub fn new(prefix: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "initial"]);

        let bin_dir = tmp.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        let xdg_dir = tmp.path().join("xdg");
        fs::create_dir_all(xdg_dir.join("tasks")).unwrap();

        let env = Self {
            tmp,
            repo_dir: fs::canonicalize(&repo_dir).unwrap(),
            bin_dir,
            xdg_dir,
        };

        let d_env = clean_env(env.tmp.path());
        let opened = open_fail_closed(&env.repo_dir, &d_env, &OpenHooks::default()).unwrap();
        TaskStore::init(&opened, &d_env, prefix, None, &test_sig_env(), true).unwrap();
        drop(opened);
        let info_dir = env.repo_dir.join(".git/info");
        fs::create_dir_all(&info_dir).unwrap();
        fs::write(info_dir.join("exclude"), "/tasks/\n/.agent-worktrees/\n").unwrap();
        env
    }

    pub fn write_user_config(&self, yaml: &str) {
        fs::write(self.xdg_dir.join("tasks/config.yml"), yaml).unwrap();
    }

    pub fn install_mock_pi(&self, script: &str) {
        write_executable(&self.bin_dir.join("pi"), script);
    }

    pub fn path_env(&self) -> String {
        let orig = std::env::var("PATH").unwrap_or_default();
        format!("{}:{orig}", self.bin_dir.display())
    }

    pub fn base_cmd(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Command {
        let mut cmd = tasks_cmd(&self.repo_dir, self.tmp.path());
        cmd.args(args)
            .env("XDG_CONFIG_HOME", &self.xdg_dir)
            .env("PATH", self.path_env());
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    pub fn run_tasks(&self, args: &[&str], extra_env: &[(&str, &str)]) -> (i32, String, String) {
        let out = self
            .base_cmd(args, extra_env)
            .stdin(Stdio::null())
            .output()
            .expect("spawn tasks");
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    pub fn run_tasks_in_pty(&self, args: &[&str], extra_env: &[(&str, &str)]) -> (i32, String) {
        let (mut master, slave) = open_pty(PtyOptions {
            size: Some(PtySize {
                rows: 24,
                cols: 120,
            }),
            disable_onlcr: true,
        });
        let (slave_in, slave_out, slave_err) = pty_stdio_all(slave);
        let mut cmd = self.base_cmd(args, &[]);
        cmd.stdin(slave_in)
            .stdout(slave_out)
            .stderr(slave_err)
            .env("TERM", "xterm-256color")
            .env("NO_COLOR", "1");
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn tasks in pty");
        drop(cmd);
        let reader = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = master.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        });
        let status = child.wait().expect("wait tasks in pty");
        (status.code().unwrap_or(-1), reader.join().unwrap())
    }

    pub fn invoke_cli(&self, args: &[&str]) -> (i32, String, String) {
        invoke_cli_with(
            &self.repo_dir,
            args,
            CliOpts {
                xdg: Some(&self.xdg_dir),
                ..CliOpts::piped(self.tmp.path())
            },
        )
    }

    pub fn create_task(&self, title: &str, body: &str) {
        let (code, _, err) = self.invoke_cli(&["create", title, "--body", body]);
        assert_eq!(code, 0, "create {title:?} failed: {err}");
    }

    pub fn task_status(&self, number: usize) -> String {
        let env = clean_env(self.tmp.path());
        let opened = open_fail_closed(&self.repo_dir, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        store.read(number).unwrap().status
    }

    pub fn task_content(&self, number: usize) -> String {
        let env = clean_env(self.tmp.path());
        let opened = open_fail_closed(&self.repo_dir, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        store.read(number).unwrap().content
    }

    pub fn state_dir(&self) -> PathBuf {
        let env = clean_env(self.tmp.path());
        let opened = open_fail_closed(&self.repo_dir, &env, &OpenHooks::default()).unwrap();
        repo_state_dir(&opened.common_dir)
    }
}
