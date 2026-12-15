pub mod args;
pub mod workflow;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::config::{UserConfig, load_user_config};
use crate::discovery::{
    DiscoveryEnv, OpenHooks, OpenedRepository, has_colocated_jj, open_fail_closed,
};
use crate::inspect::{STATUS_IGNORED, STATUS_WT_NEW, read_head, status_and_index_audit};
use crate::process::{
    InteractiveOutcome, run_interactive_detailed_with_files, run_piped_stdin_interactive,
    signal_name,
};
use crate::query::{QueryExpr, QueryRecord, format_utc_rfc3339};
use crate::safe_fs::{SafeFsError, read_bounded_stream, read_regular_file};
use crate::state::{LockError, StateLock, repo_state_dir};
use crate::store::{
    Activity, BRANCH, RepoConfig, Task, TaskHistory, TaskStore, append_note, format_id,
    parse_status, parse_title_header, parse_topic, task_filename, valid_status, valid_title,
    valid_topic, validate_destination_name, with_description, with_status, with_title,
};
use crate::tail::{now_unix_secs, open_validated_tail_session, tail_session_file};
use crate::terminal::{self, Presentation, ProgramStatus};
use crate::transactions::{SignatureEnv, branch_signatures};

use args::{
    AutoCorrect, DETACHED_COMMAND_NAME, OptKind, ParsedArgs, closest_command, find_command,
    format_command_help, format_general_help, parse_command_args_with_correction,
};

pub use crate::sys::adopt_inherited_fd as adopt_inherited_ready_fd;
use workflow::{
    ActivityState, DetachedReadyReporter, EditorDraft, EditorRunError, PARALLEL_TERMINATE_GRACE,
    ParallelError, ParallelRunOptions, PathFormatter, PiSessionDirs, WatchError, WorkflowError,
    acquire_task_lock, build_status_report_with_errors, canonicalize_best_effort,
    check_task_unlocked, checkout_use_lock_path, create_editor_draft,
    describe_task_activity_in_state, find_checkout, find_executable_in_path,
    launch_detached_background, launch_parallel_runs_with_stdout_status, launch_pi_with_status,
    merge_task_with_presentation_and_cwd, render_status_report, resolve_editor_command,
    run_cleanup, run_detached_command, run_editor_command, task_branch_number,
    watch_status_interactive,
};

const fn resolve_version<'a>(
    release_version: Option<&'a str>,
    build_version: Option<&'a str>,
    fallback: &'a str,
) -> &'a str {
    match release_version {
        Some(v) if !v.is_empty() => v,
        _ => match build_version {
            Some(v) if !v.is_empty() => v,
            _ => fallback,
        },
    }
}

pub const VERSION: &str = resolve_version(
    option_env!("TASKS_RELEASE_VERSION"),
    option_env!("TASKS_BUILD_VERSION"),
    concat!("v", env!("CARGO_PKG_VERSION")),
);

pub struct CliContext<'a> {
    pub cwd: PathBuf,
    pub env: DiscoveryEnv,
    pub sig_env: SignatureEnv,
    pub xdg_config_home: Option<PathBuf>,
    pub pi_coding_agent_dir: Option<PathBuf>,
    pub pi_coding_agent_session_dir: Option<PathBuf>,
    pub stdin_is_tty: bool,
    pub stdout_is_tty: bool,
    pub stderr_is_tty: bool,
    pub stdout_columns: usize,
    pub stderr_columns: usize,
    pub tmux: Option<String>,
    pub term: Option<String>,
    pub no_color: Option<String>,
    pub terminal_status_env: Option<String>,
    pub stdin: Option<&'a mut dyn Read>,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    /// Pre-owned readiness pipe/file for internal `__run-detached` invocations.
    ///
    /// Process startup (`src/main.rs`) populates this once by adopting an
    /// inherited numeric `--ready-fd` before opening other descriptors;
    /// in-process callers and tests can supply an already-owned `fs::File`
    /// directly instead of passing numeric `--ready-fd` to safe `run_cli`.
    pub detached_ready_file: Option<fs::File>,
}

impl<'a> CliContext<'a> {
    pub fn from_process(
        stdin: &'a mut dyn Read,
        stdout: &'a mut dyn Write,
        stderr: &'a mut dyn Write,
        stdin_is_tty: bool,
        stdout_is_tty: bool,
        stderr_is_tty: bool,
    ) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let env = DiscoveryEnv::from_process_env();
        let sig_env = SignatureEnv {
            author_name: std::env::var("GIT_AUTHOR_NAME").ok(),
            author_email: std::env::var("GIT_AUTHOR_EMAIL").ok(),
            author_date: std::env::var("GIT_AUTHOR_DATE").ok(),
            committer_name: std::env::var("GIT_COMMITTER_NAME").ok(),
            committer_email: std::env::var("GIT_COMMITTER_EMAIL").ok(),
            committer_date: std::env::var("GIT_COMMITTER_DATE").ok(),
            fallback_unix_secs: now_unix_secs(),
        };
        let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let pi_coding_agent_dir = std::env::var_os("PI_CODING_AGENT_DIR").map(PathBuf::from);
        let pi_coding_agent_session_dir =
            std::env::var_os("PI_CODING_AGENT_SESSION_DIR").map(PathBuf::from);
        let tmux = std::env::var("TMUX").ok();
        let term = std::env::var("TERM").ok();
        let no_color = std::env::var_os("NO_COLOR").map(|v| v.to_string_lossy().into_owned());
        let terminal_status_env = std::env::var("TASKS_TERMINAL_STATUS").ok();
        let stdout_columns = if stdout_is_tty {
            terminal::columns_fd(io::stdout().as_fd())
        } else {
            0
        };
        let stderr_columns = if stderr_is_tty {
            terminal::columns_fd(io::stderr().as_fd())
        } else {
            0
        };
        Self {
            cwd,
            env,
            sig_env,
            xdg_config_home,
            pi_coding_agent_dir,
            pi_coding_agent_session_dir,
            stdin_is_tty,
            stdout_is_tty,
            stderr_is_tty,
            stdout_columns,
            stderr_columns,
            tmux,
            term,
            no_color,
            terminal_status_env,
            stdin: Some(stdin),
            stdout,
            stderr,
            detached_ready_file: None,
        }
    }

    pub fn stdout_presentation(&self) -> Presentation {
        Presentation::new(
            self.stdout_is_tty,
            self.no_color.as_deref(),
            self.term.as_deref(),
            self.stdout_columns,
        )
    }

    pub fn stderr_presentation(&self) -> Presentation {
        Presentation::new(
            self.stderr_is_tty,
            self.no_color.as_deref(),
            self.term.as_deref(),
            self.stderr_columns,
        )
    }

    /// Compute tail ANSI coloring using `NO_COLOR` presence (`ctx.no_color.is_none()`).
    pub fn stdout_color(&self) -> bool {
        self.stdout_is_tty && self.no_color.is_none() && self.term.as_deref() != Some("dumb")
    }

    fn stderr_text(&self, s: &str) -> String {
        if self.stderr_is_tty {
            terminal::plain(s)
        } else {
            s.to_owned()
        }
    }

    fn stderr_inline(&self, s: &str) -> String {
        if self.stderr_is_tty {
            terminal::without_controls(&terminal::plain(s))
        } else {
            s.to_owned()
        }
    }

    fn write_error(&mut self, msg: &str) {
        let formatted = self.stderr_text(msg);
        let _ = writeln!(self.stderr, "tasks: {formatted}");
    }
}

fn resolve_terminal_status(user_cfg: &UserConfig, ctx: &CliContext<'_>) -> Result<bool, String> {
    user_cfg
        .resolve_terminal_status(ctx.terminal_status_env.as_deref())
        .map_err(|e| format!("TASKS_TERMINAL_STATUS: {e}"))
}

fn make_program_status(enabled: bool, ctx: &CliContext<'_>) -> ProgramStatus {
    if !enabled {
        return ProgramStatus::new(false, "", "");
    }
    ProgramStatus::new(
        ctx.stdout_is_tty,
        ctx.tmux.as_deref().unwrap_or(""),
        ctx.term.as_deref().unwrap_or(""),
    )
}

/// If `argv` invokes the internal detached worker (`__run-detached`) with
/// valid arguments (not `--help`) and a numeric `--ready-fd >= 3`, strip that
/// `--ready-fd` option from `argv` and return the raw descriptor number so the
/// binary entrypoint (`src/main.rs`) can adopt it once at process startup
/// before opening any other descriptors.
///
/// Returns `None` without modifying `argv` for all other commands, `--help`,
/// missing/invalid `--ready-fd`, or CLI usage errors (which `run_cli` reports
/// with exit code 2).
pub fn take_startup_detached_ready_fd(argv: &mut Vec<String>) -> Option<i32> {
    if argv.first().map(String::as_str) != Some(DETACHED_COMMAND_NAME) {
        return None;
    }
    let spec = find_command(DETACHED_COMMAND_NAME)?;
    let parsed = parse_command_args_with_correction(spec, &argv[1..], None).ok()?;
    if parsed.help {
        return None;
    }
    let raw = parsed.value("--ready-fd")?;
    let ready_fd: i32 = raw.parse().ok()?;
    if ready_fd < 3 {
        return None;
    }

    let mut i = 1;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" {
            break;
        }
        if arg.starts_with("--ready-fd=") {
            argv.remove(i);
            break;
        }
        if arg == "--ready-fd" {
            let end = (i + 2).min(argv.len());
            argv.drain(i..end);
            break;
        }
        if !arg.contains('=')
            && spec
                .options
                .iter()
                .any(|&(opt, kind)| opt == arg && kind == OptKind::Value)
        {
            i += 2;
            continue;
        }
        i += 1;
    }

    Some(ready_fd)
}

pub fn run_cli(argv: &[String], ctx: &mut CliContext<'_>) -> i32 {
    if argv.is_empty() {
        return match cmd_bare_recent(ctx) {
            Ok(()) => {
                if let Err(e) = ctx.stdout.flush() {
                    ctx.write_error(&e.to_string());
                    return 1;
                }
                0
            }
            Err(CommandError::Usage(msg)) => {
                ctx.write_error(&msg);
                2
            }
            Err(CommandError::Message(e)) => {
                ctx.write_error(&e);
                1
            }
            Err(CommandError::Interrupted(sig)) => {
                let _ = ctx.stdout.flush();
                let _ = ctx.stderr.flush();
                crate::sys::reraise_signal(sig)
            }
            Err(CommandError::Exit { code, message }) => {
                if !message.is_empty() {
                    ctx.write_error(&message);
                }
                code
            }
        };
    }

    let first = argv[0].as_str();
    if first == "-h" || first == "--help" {
        if let Err(e) =
            write!(ctx.stdout, "{}", format_general_help()).and_then(|()| ctx.stdout.flush())
        {
            ctx.write_error(&e.to_string());
            return 1;
        }
        return 0;
    }
    if argv.len() == 1 && first == "--version" {
        if let Err(e) = writeln!(ctx.stdout, "{VERSION}").and_then(|()| ctx.stdout.flush()) {
            ctx.write_error(&e.to_string());
            return 1;
        }
        return 0;
    }

    let (spec, corrected_from) = match find_command(first) {
        Some(s) => (s, None),
        None => {
            if let Some(closest) = closest_command(first) {
                if closest.auto_correct == AutoCorrect::Never {
                    ctx.write_error(&format!(
                        "subcommand `{first}` does not exist; did you mean `{}`?",
                        closest.name
                    ));
                    return 2;
                }
                (closest, Some(first))
            } else {
                ctx.write_error(&format!("unknown command: {first}"));
                return 2;
            }
        }
    };

    let parsed = match parse_command_args_with_correction(spec, &argv[1..], corrected_from) {
        Ok(p) => p,
        Err(e) => {
            ctx.write_error(&e);
            return 2;
        }
    };

    if let Some(from) = corrected_from {
        let display_from = ctx.stderr_inline(from);
        if let Err(e) = writeln!(
            ctx.stderr,
            "warning: subcommand `{display_from}` does not exist; using `{}` instead.",
            spec.name
        ) {
            ctx.write_error(&e.to_string());
            return 1;
        }
    }

    if parsed.help {
        let text = if spec.hidden {
            format_general_help()
        } else {
            format_command_help(spec)
        };
        if let Err(e) = write!(ctx.stdout, "{text}").and_then(|()| ctx.stdout.flush()) {
            ctx.write_error(&e.to_string());
            return 1;
        }
        return 0;
    }

    let result = dispatch(spec.name, &parsed, ctx);

    match result {
        Ok(()) => {
            if let Err(e) = ctx.stdout.flush() {
                ctx.write_error(&e.to_string());
                return 1;
            }
            0
        }
        Err(CommandError::Usage(msg)) => {
            ctx.write_error(&msg);
            2
        }
        Err(CommandError::Message(e)) => {
            ctx.write_error(&e);
            1
        }
        Err(CommandError::Interrupted(sig)) => {
            let _ = ctx.stdout.flush();
            let _ = ctx.stderr.flush();
            crate::sys::reraise_signal(sig)
        }
        Err(CommandError::Exit { code, message }) => {
            if !message.is_empty() {
                ctx.write_error(&message);
            }
            code
        }
    }
}

enum CommandError {
    Usage(String),
    Message(String),
    Interrupted(i32),
    Exit { code: i32, message: String },
}

fn io_err(err: io::Error) -> CommandError {
    CommandError::Message(err.to_string())
}

impl From<String> for CommandError {
    fn from(msg: String) -> Self {
        Self::Message(msg)
    }
}

impl From<WorkflowError> for CommandError {
    fn from(err: WorkflowError) -> Self {
        match err {
            WorkflowError::Message(msg) => Self::Message(msg),
            WorkflowError::Exit { code, message } => Self::Exit { code, message },
            WorkflowError::Interrupted(sig) => Self::Interrupted(sig),
            WorkflowError::Reported(code) => Self::Exit {
                code: if code != 0 { code } else { 1 },
                message: String::new(),
            },
        }
    }
}

fn dispatch(name: &str, args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    match name {
        "version" => {
            writeln!(ctx.stdout, "{VERSION}").map_err(io_err)?;
            Ok(())
        }
        "help" => {
            let text = if let Some(cmd) = args.positional.first() {
                let spec = find_command(cmd)
                    .filter(|s| !s.hidden)
                    .ok_or_else(|| CommandError::Usage(format!("unknown command: {cmd}")))?;
                format_command_help(spec)
            } else {
                format_general_help()
            };
            write!(ctx.stdout, "{text}").map_err(io_err)?;
            Ok(())
        }
        "config" => {
            let cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
            let formatted = cfg.format_yaml();
            if !formatted.is_empty() {
                write!(ctx.stdout, "{formatted}").map_err(io_err)?;
            }
            Ok(())
        }
        "init" => cmd_init(ctx),
        "list" => cmd_list(args, ctx, None),
        "search" => {
            let pattern = args.positional[0].clone();
            cmd_list(args, ctx, Some(&pattern))
        }
        "check" => cmd_check(ctx),
        "create" => cmd_create(args, ctx),
        "comment" => cmd_note(args, ctx, false),
        "close" => cmd_note(args, ctx, true),
        "edit" => cmd_edit(args, ctx),
        "archive" => cmd_archive(args, ctx, true),
        "unarchive" => cmd_archive(args, ctx, false),
        "store" => cmd_store(args, ctx),
        "worktree" => cmd_worktree(args, ctx),
        "tail" => cmd_tail(args, ctx),
        "cleanup" => cmd_cleanup(args, ctx),
        "show" => cmd_show(args, ctx),
        "sh" => cmd_sh(args, ctx),
        "merge" => cmd_merge(args, ctx),
        "status" | "st" => cmd_status(args, ctx),
        "pi" => cmd_pi_or_run(args, ctx, true),
        "run" => cmd_pi_or_run(args, ctx, false),
        "go" => cmd_go(args, ctx),
        DETACHED_COMMAND_NAME => cmd_run_detached(args, ctx),
        _ => Err(CommandError::Usage(format!("unknown command: {name}"))),
    }
}

fn open_repo(ctx: &CliContext<'_>) -> Result<OpenedRepository, String> {
    open_fail_closed(&ctx.cwd, &ctx.env, &OpenHooks::default())
}

/// Return `true` when `opened` was discovered from the project root (or a
/// non-worktree subdirectory) of a bare repository + worktrees layout: a bare
/// `<root>/.git` (`core.bare = true`, `git_dir == common_dir`) where
/// `opened.work_dir` is `Some(<root>)`, matching the `.git` exemption
/// in `is_implicit_git_directory` (`src/discovery.rs`).
fn is_bare_repo_worktrees_root(opened: &OpenedRepository) -> bool {
    opened.git_dir == opened.common_dir
        && opened.repo.is_bare()
        && opened.common_dir.file_name() == Some(OsStr::new(".git"))
        && opened
            .work_dir
            .as_deref()
            .is_some_and(|wd| opened.common_dir.parent() == Some(wd))
}

/// Require that a mutating or launching task command runs from either a normal
/// or linked worktree or the project root of a bare repository + worktrees layout.
///
/// Rejects traditional bare repositories (such as `repos/example.git/`, where
/// `opened.work_dir.is_none()` and `common_dir.parent()` would point outside
/// the repository), invocations from inside a `.git` directory itself
/// (`opened.work_dir.is_none()`), and bare repositories reached via a `.git`
/// gitlink outside the container.
fn require_worktree_or_project_root(opened: &OpenedRepository) -> Result<(), CommandError> {
    if opened.work_dir.is_none()
        || (opened.git_dir == opened.common_dir
            && opened.repo.is_bare()
            && !is_bare_repo_worktrees_root(opened))
    {
        return Err(CommandError::Message(
            "run task commands from a worktree or project root".to_string(),
        ));
    }
    Ok(())
}

fn resolve_task_numbers(
    args: &ParsedArgs,
    expected_prefix: &str,
) -> Result<Vec<usize>, CommandError> {
    let mut seen = std::collections::HashSet::with_capacity(args.tasks.len());
    let mut nums = Vec::with_capacity(args.tasks.len());
    for task in &args.tasks {
        let id = format_id(expected_prefix, task.number);
        if let Some(ref pref) = task.prefix {
            if pref != expected_prefix {
                return Err(CommandError::Usage(format!(
                    "unexpected task prefix {pref}; use {id} or {}",
                    task.number
                )));
            }
        }
        if !seen.insert(task.number) {
            return Err(CommandError::Usage(format!("duplicate task number: {id}")));
        }
        nums.push(task.number);
    }
    Ok(nums)
}

const MAX_BODY_INPUT_BYTES: u64 = 8 << 20;

fn read_bounded_reader(reader: &mut dyn Read, max_bytes: u64) -> Result<Vec<u8>, SafeFsError> {
    let mut buf = Vec::new();
    let mut limited = reader.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut buf).map_err(SafeFsError::Io)?;
    if (buf.len() as u64) > max_bytes {
        return Err(SafeFsError::TooLarge(max_bytes));
    }
    Ok(buf)
}

fn read_body_input<'r>(
    cwd: &Path,
    args: &ParsedArgs,
    stdin: Option<&mut (dyn Read + 'r)>,
) -> Result<Option<String>, String> {
    let body = args.value("--body");
    let body_file = args.value("--body-file");
    if body.is_some() && body_file.is_some() {
        return Err("cannot pass both --body and --body-file".to_string());
    }
    let raw_text = if let Some(b) = body {
        b.to_owned()
    } else if let Some(bf) = body_file {
        let bytes = if bf == "-" {
            if let Some(reader) = stdin {
                read_bounded_reader(reader, MAX_BODY_INPUT_BYTES)
            } else {
                let mut stdin_handle = io::stdin();
                read_bounded_reader(&mut stdin_handle, MAX_BODY_INPUT_BYTES)
            }
            .map_err(|e| format!("read stdin: {e}"))?
        } else {
            let raw_path = Path::new(bf);
            let path = if raw_path.is_absolute() {
                raw_path.to_path_buf()
            } else {
                cwd.join(raw_path)
            };
            read_bounded_stream(&path, MAX_BODY_INPUT_BYTES)
                .map_err(|e| format!("read --body-file {bf:?}: {e}"))?
        };
        String::from_utf8(bytes).map_err(|_| "task text must be UTF-8".to_string())?
    } else {
        return Ok(None);
    };

    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return Err("task text must not be empty".to_string());
    }
    Ok(Some(trimmed.to_owned()))
}

const NEEDS_UPDATED_SENTINEL: &str = "\0__TASKS_NEEDS_UPDATED__";

struct QueryMatcher<'a> {
    expr: Option<&'a QueryExpr>,
    store: &'a TaskStore<'a>,
    history: Option<TaskHistory<'a>>,
}

impl<'a> QueryMatcher<'a> {
    fn new(expr: Option<&'a QueryExpr>, store: &'a TaskStore<'a>) -> Self {
        Self {
            expr,
            store,
            history: None,
        }
    }

    fn ensure_history(&mut self) -> &mut TaskHistory<'a> {
        let store = self.store;
        self.history
            .get_or_insert_with(|| store.task_history(store.head_id))
    }

    fn prefetch(&mut self, tasks: &[Task]) -> Result<(), String> {
        let Some(expr) = self.expr else {
            return Ok(());
        };
        if tasks.is_empty() {
            return Ok(());
        }
        let mut needed = Vec::new();
        for task in tasks {
            let rec = QueryRecord {
                status: &task.status,
                title: &task.title,
            };
            match expr.evaluate(&rec, || Err(NEEDS_UPDATED_SENTINEL.to_string())) {
                Err(ref e) if e == NEEDS_UPDATED_SENTINEL => needed.push(task.number),
                Err(e) => return Err(e),
                Ok(_) => {}
            }
        }
        if needed.is_empty() {
            return Ok(());
        }
        let _ = self.ensure_history().last_updates(&needed)?;
        Ok(())
    }

    fn matches(&mut self, task: &Task) -> Result<bool, String> {
        self.matches_with_updated(task).map(|(matched, _)| matched)
    }

    fn matches_with_updated(&mut self, task: &Task) -> Result<(bool, Option<i64>), String> {
        let Some(expr) = self.expr else {
            return Ok((true, None));
        };
        let rec = QueryRecord {
            status: &task.status,
            title: &task.title,
        };
        let mut cached: Option<i64> = None;
        let num = task.number;
        let matched = expr.evaluate(&rec, || {
            if let Some(ts) = cached {
                return Ok(ts);
            }
            let ts = self.ensure_history().last_update(num)?.unix_secs;
            cached = Some(ts);
            Ok(ts)
        })?;
        Ok((matched, cached))
    }
}

fn print_task_listing(
    p: Presentation,
    out: &mut dyn Write,
    store: &TaskStore<'_>,
    env: &DiscoveryEnv,
    selected: &[Task],
    heading: Option<&str>,
) -> Result<(), String> {
    let mut markers: HashMap<String, &'static str> = HashMap::new();
    if store.checked_out && !selected.is_empty() {
        let wt = open_fail_closed(&store.worktree_path, env, &OpenHooks::default())?;
        let rel_paths: Vec<String> = selected.iter().map(|t| store.relative_path(t)).collect();
        let path_refs: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
        let (changes, _) = status_and_index_audit(&wt, true, Some(&path_refs))?;
        for change in changes {
            let marker = if change.status & (STATUS_WT_NEW | STATUS_IGNORED) != 0 {
                "?"
            } else {
                "M"
            };
            markers.insert(change.path, marker);
        }
    }

    if let Some(h) = heading {
        if !h.is_empty() {
            writeln!(out, "{h}").map_err(|e| e.to_string())?;
        }
    }

    let (id_width, status_width) = if p.interactive {
        let iw = selected.iter().map(|t| t.id().len()).max().unwrap_or(0);
        let sw = selected.iter().map(|t| t.status.len()).max().unwrap_or(0);
        (iw, sw)
    } else {
        (0, 0)
    };

    for t in selected {
        let id = t.id();
        let (after_id, after_status) = if p.interactive {
            (
                " ".repeat(id_width.saturating_sub(id.len()) + 2),
                " ".repeat(status_width.saturating_sub(t.status.len()) + 2),
            )
        } else {
            ("\t".to_string(), "\t".to_string())
        };
        let mut suffix = String::new();
        if t.archived {
            suffix.push_str(" (archived)");
        }
        let rel = store.relative_path(t);
        if let Some(marker) = markers.get(&rel) {
            suffix.push_str(" (");
            suffix.push_str(&p.change_marker(marker));
            suffix.push(')');
        }
        writeln!(
            out,
            "{}{after_id}{}{after_status}{}{suffix}",
            p.paint(&id, "4"),
            p.status(&t.status),
            p.paint(&t.title, "3"),
        )
        .map_err(|e| e.to_string())?;
        for act in &t.activity {
            let mut act_suffix = String::new();
            if !act.session.is_empty() {
                act_suffix = format!("; Pi session: {}", p.inline(&act.session));
            } else if let Some(ref sid) = act.session_id {
                act_suffix = format!("; Pi session: {}", p.inline(sid));
            }
            writeln!(out, "  Worktree: {}{act_suffix}", p.inline(&act.worktree))
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

struct ListingOptions<'a> {
    status: Option<&'a str>,
    pattern: Option<&'a str>,
    recent: bool,
    include_archived: bool,
    verbose: bool,
    json: bool,
    query: Option<&'a QueryExpr>,
}

fn join_scan_error(
    res: Result<(), CommandError>,
    scan_err: Option<String>,
    stdout: &mut dyn Write,
) -> Result<(), CommandError> {
    let Some(se) = scan_err else {
        return res;
    };
    let flush_err = stdout.flush().err().map(|e| e.to_string());
    let incomplete = format!("incomplete task results: {se}");
    match res {
        Ok(()) => {
            if let Some(fe) = flush_err {
                Err(CommandError::Message(format!("{fe}\n{incomplete}")))
            } else {
                Err(CommandError::Message(incomplete))
            }
        }
        Err(CommandError::Message(m)) => Err(CommandError::Message(format!("{m}\n{incomplete}"))),
        Err(other) => Err(other),
    }
}

fn list_tasks(ctx: &mut CliContext<'_>, opts: ListingOptions<'_>) -> Result<(), CommandError> {
    if let Some(s) = opts.status {
        if s != "all" && !valid_status(s) {
            return Err(CommandError::Usage(format!("invalid status: {s}")));
        }
    }

    let opened = open_repo(ctx)?;
    let p = ctx.stdout_presentation();
    let cwd = ctx.cwd.clone();
    let store = TaskStore::open(&opened, &ctx.env)?;
    let scan_result = store.scan_with_errors(opts.include_archived, false)?;
    let scan_err = scan_result.joined_error();
    let stdout = &mut *ctx.stdout;
    let stderr = &mut *ctx.stderr;
    let env = &ctx.env;

    let body_res: Result<(), CommandError> = (|| {
        let pattern_lower = opts.pattern.map(|p| p.to_lowercase());
        let state_dir = repo_state_dir(&opened.common_dir);
        let activity_state = ActivityState::read(&state_dir)?;
        let rel_base = opened.work_dir.as_deref().unwrap_or(cwd.as_path());

        let mut has_active = false;
        let mut has_blocked = false;
        struct ListedCandidate {
            task: Task,
            effective_status: String,
            record: Option<workflow::TaskSessionRecord>,
        }
        let mut candidates = Vec::with_capacity(scan_result.tasks.len());
        let mut candidate_tasks = Vec::with_capacity(scan_result.tasks.len());

        for t in scan_result.tasks {
            if let Some(ref pat) = pattern_lower {
                if !t.title.to_lowercase().contains(pat) {
                    continue;
                }
            }
            let described = describe_task_activity_in_state(&activity_state, &t, opts.verbose)?;
            let effective_status = described.status;
            has_active = has_active || effective_status == "active";
            has_blocked = has_blocked || effective_status == "blocked";
            let status_ok = if opts.recent {
                true
            } else {
                match opts.status {
                    None => {
                        if opts.pattern.is_some() {
                            true
                        } else {
                            matches!(effective_status.as_str(), "open" | "active" | "blocked")
                        }
                    }
                    Some("all") => true,
                    Some(exact) => effective_status == exact,
                }
            };
            if !status_ok {
                continue;
            }
            candidate_tasks.push(t.clone());
            candidates.push(ListedCandidate {
                task: t,
                effective_status,
                record: described.record,
            });
        }

        let mut matcher = QueryMatcher::new(opts.query, &store);
        matcher.prefetch(&candidate_tasks)?;

        let mut selected = Vec::with_capacity(candidates.len());
        let paths = if opts.verbose && !opts.json {
            Some(PathFormatter::for_env(&cwd, env))
        } else {
            None
        };
        for cand in candidates {
            if !matcher.matches(&cand.task)? {
                continue;
            }
            let mut t = cand.task;
            t.status = cand.effective_status;
            if opts.verbose {
                if let Some(rec) = cand.record {
                    let (wt, session) = if let Some(ref paths) = paths {
                        let wt = if rec.worktree.is_empty() {
                            String::new()
                        } else {
                            paths.format(&rec.worktree)
                        };
                        let session = if rec.session_file.is_empty() {
                            String::new()
                        } else {
                            paths.format(&rec.session_file)
                        };
                        (wt, session)
                    } else {
                        let wt = if rec.worktree.is_empty() {
                            String::new()
                        } else {
                            path_relative_to(Path::new(&rec.worktree), rel_base)
                                .display()
                                .to_string()
                        };
                        (wt, rec.session_file)
                    };
                    if !wt.is_empty() || !session.is_empty() || rec.session_id.is_some() {
                        t.activity.push(Activity {
                            worktree: wt,
                            session_id: rec.session_id,
                            session,
                        });
                    }
                }
            }
            selected.push(t);
        }

        if opts.json {
            let json = serde_json::to_string_pretty(&selected).map_err(|e| e.to_string())?;
            writeln!(stdout, "{json}").map_err(io_err)?;
            return Ok(());
        }

        let heading = if opts.recent {
            if selected.len() > 10 {
                selected.drain(..selected.len() - 10);
            }
            selected.reverse();
            Some(p.paint("Recent tasks:", "1"))
        } else {
            None
        };

        print_task_listing(p, stdout, &store, env, &selected, heading.as_deref())?;

        if selected.is_empty() && scan_err.is_none() {
            if opts.query.is_some() || opts.pattern.is_some() {
                let _ = writeln!(stderr, "No tasks match the specified filters.");
            } else if opts.recent {
                writeln!(
                    stdout,
                    "No tasks yet. Create one with: `tasks create \"Task title\"`"
                )
                .map_err(io_err)?;
            } else if opts.status.is_none() || opts.status == Some("open") {
                if has_active || has_blocked {
                    let _ = writeln!(stderr, "There are no available open tasks.");
                    if has_active {
                        let _ = writeln!(
                            stderr,
                            "Run `tasks list active --verbose` to see active work."
                        );
                    }
                    if has_blocked {
                        let _ = writeln!(
                            stderr,
                            "Run `tasks list blocked` to see tasks waiting for a decision or other input."
                        );
                    }
                } else {
                    let _ = writeln!(
                        stderr,
                        "There are no uncompleted tasks.\nRun `tasks list done` or `tasks list merged` to see completed tasks."
                    );
                }
            }
        }

        if opts.recent {
            writeln!(stdout).map_err(io_err)?;
            write!(stdout, "{}", format_general_help()).map_err(io_err)?;
        }
        Ok(())
    })();

    join_scan_error(body_res, scan_err, stdout)
}

fn cmd_bare_recent(ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    list_tasks(
        ctx,
        ListingOptions {
            status: None,
            pattern: None,
            recent: true,
            include_archived: false,
            verbose: false,
            json: false,
            query: None,
        },
    )
}

fn cmd_init(ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    require_worktree_or_project_root(&opened)?;
    let wt_path = TaskStore::ensure_checkout(&opened, &ctx.env)?;
    let disp = wt_path.display().to_string();
    writeln!(ctx.stdout, "{}", ctx.stdout_presentation().inline(&disp)).map_err(io_err)?;
    if has_colocated_jj(&opened) {
        let _ = writeln!(
            ctx.stderr,
            "Note: colocated Jujutsu repository detected; see https://github.com/wincent/tasks/blob/main/docs/usage/jujutsu.md for recommended jj settings and caveats."
        );
    }
    Ok(())
}

fn cmd_list(
    args: &ParsedArgs,
    ctx: &mut CliContext<'_>,
    title_filter: Option<&str>,
) -> Result<(), CommandError> {
    if title_filter.is_none() && args.value("--status").is_some() && !args.positional.is_empty() {
        return Err(CommandError::Usage(
            "positional status and --status are mutually exclusive".to_string(),
        ));
    }

    let status_arg = args
        .value("--status")
        .or_else(|| {
            if title_filter.is_none() {
                args.positional.first().map(String::as_str)
            } else {
                None
            }
        })
        .filter(|s| !s.is_empty());

    list_tasks(
        ctx,
        ListingOptions {
            status: status_arg,
            pattern: title_filter,
            recent: false,
            include_archived: args.flag("--include-archived"),
            verbose: args.flag("--verbose"),
            json: args.flag("--json"),
            query: args.query.as_ref(),
        },
    )
}

fn render_markdown(content: &str, raw: bool, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    if raw || !ctx.stdout_is_tty {
        write!(ctx.stdout, "{content}").map_err(io_err)?;
        return Ok(());
    }

    let sanitized = terminal::plain(content);
    if let Some(glow) =
        find_executable_in_path("glow", std::env::var_os("PATH").as_deref(), &ctx.cwd)
    {
        let _ = ctx.stdout.flush();
        let _ = ctx.stderr.flush();
        let (outcome, write_err) =
            run_piped_stdin_interactive(&glow, &["-"], &ctx.cwd, sanitized.as_bytes());
        match outcome {
            InteractiveOutcome::Exited(0) if write_err.is_none() => return Ok(()),
            InteractiveOutcome::Interrupted(sig) => return Err(CommandError::Interrupted(sig)),
            other => {
                let detail = match other {
                    InteractiveOutcome::Exited(0) => write_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "unknown error".to_string()),
                    InteractiveOutcome::Exited(code) => format!("exit status {code}"),
                    InteractiveOutcome::Signaled(sig) => format!("signal: {}", signal_name(sig)),
                    InteractiveOutcome::SpawnError { message, .. }
                    | InteractiveOutcome::WaitError { message } => message,
                    InteractiveOutcome::Interrupted(_) => unreachable!(),
                };
                let err_text = ctx.stderr_text(&detail);
                let _ = writeln!(
                    ctx.stderr,
                    "tasks: glow failed ({err_text}); showing raw Markdown"
                );
            }
        }
    }

    write!(ctx.stdout, "{sanitized}").map_err(io_err)?;
    Ok(())
}

fn cmd_show(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let task = if let Some(&n) = nums.first() {
        store.read_for_display(n)?
    } else {
        store.read_latest()?
    };

    let raw_mode = args.flag("--raw");
    let content = if task.archived {
        let notice = format!("{} is archived.", task.id());
        if raw_mode {
            let _ = writeln!(ctx.stderr, "{notice}");
            task.content
        } else {
            format!("> {notice}\n\n{}", task.content)
        }
    } else {
        task.content
    };
    render_markdown(&content, raw_mode, ctx)
}

fn cmd_check(ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let count = store.check_all_tasks()?;
    writeln!(ctx.stdout, "Checked {count} task(s): OK").map_err(io_err)?;
    Ok(())
}

fn validate_task_destination(content: &str, config: &RepoConfig) -> Result<String, String> {
    let dest = match parse_topic(content)? {
        Some(t) => t,
        None => config.default_target_branch.clone(),
    };
    validate_destination_name(&dest, &config.prefix, &config.task_branch_prefix)?;
    Ok(dest)
}

fn same_file_version(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.size() == b.size()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

fn finish_draft_result<T>(
    draft: Option<EditorDraft>,
    result: Result<T, CommandError>,
    stderr: &mut dyn Write,
    stderr_is_tty: bool,
) -> Result<T, CommandError> {
    if let Some(d) = draft {
        if result.is_ok() {
            d.remove();
        } else {
            d.retain_notice(stderr, stderr_is_tty);
        }
    }
    result
}

struct BodyEditorSpec<'a> {
    prompt: Option<String>,
    kind: &'a str,
    operation: &'a str,
    draft_label: &'a str,
}

fn run_body_editor(
    state_dir: &Path,
    cwd: &Path,
    stderr: &mut dyn Write,
    stderr_is_tty: bool,
    spec: BodyEditorSpec<'_>,
) -> Result<(String, EditorDraft), CommandError> {
    let editor_cmd = resolve_editor_command()?;
    let draft = create_editor_draft(state_dir, "task-", "body.md", b"", spec.draft_label)?;
    if let Some(banner) = spec.prompt {
        let _ = writeln!(stderr, "{banner}");
        let _ = stderr.flush();
    }
    if let Err(err) = run_editor_command(&editor_cmd, cwd, &draft.path) {
        draft.remove();
        return Err(match err {
            EditorRunError::SpawnFailed(msg) | EditorRunError::NonZeroExit(msg) => {
                CommandError::Message(format!("{} cancelled: {msg}", spec.operation))
            }
            EditorRunError::Interrupted(sig) => CommandError::Interrupted(sig),
        });
    }
    let bytes = match read_regular_file(&draft.path, true) {
        Ok((data, _)) => data,
        Err(e) => {
            draft.remove();
            return Err(CommandError::Message(format!("read edited draft: {e}")));
        }
    };
    let text = match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => {
            draft.retain_notice(stderr, stderr_is_tty);
            return Err(CommandError::Message(
                "editor body must be UTF-8".to_string(),
            ));
        }
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        draft.remove();
        return Err(CommandError::Message(format!(
            "empty {}; {} cancelled",
            spec.kind, spec.operation
        )));
    }
    Ok((trimmed.to_owned(), draft))
}

fn cmd_create(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let title = args.positional[0].trim();
    if !valid_title(title) {
        return Err(CommandError::Message(
            "title must be nonempty, single-line text without backslashes or U+2215 (∕)"
                .to_string(),
        ));
    }
    if let Some(topic) = args.value("--topic") {
        if !valid_topic(topic) {
            return Err(CommandError::Usage(format!(
                "invalid topic branch name {topic:?}"
            )));
        }
    }

    let opened = open_repo(ctx)?;
    require_worktree_or_project_root(&opened)?;
    if let Some(topic) = args.value("--topic") {
        let store = TaskStore::open(&opened, &ctx.env)?;
        validate_destination_name(
            topic,
            &store.config.prefix,
            &store.config.task_branch_prefix,
        )
        .map_err(CommandError::Usage)?;
    }
    let body_input = read_body_input(&ctx.cwd, args, ctx.stdin.as_deref_mut())?;
    let _ = branch_signatures(&opened, &ctx.env, BRANCH, &ctx.sig_env)?;
    let state_dir = repo_state_dir(&opened.common_dir);

    let (body, draft) = match body_input {
        Some(b) => (b, None),
        None => {
            if !ctx.stdin_is_tty || !ctx.stderr_is_tty {
                return Err(CommandError::Message(
                    "--body or --body-file is required outside an interactive terminal (use `--body-file -` for stdin)"
                        .to_string(),
                ));
            }
            {
                let store = TaskStore::open(&opened, &ctx.env)?;
                store.require_clean(&[])?;
            }
            let prompt = if !ctx.stdout_is_tty {
                let p = ctx.stderr_presentation();
                Some(format!(
                    "{} {}\nWrite the description, then save and quit. Leave it empty to cancel.",
                    p.paint("Creating task:", "1"),
                    p.paint(title, "3"),
                ))
            } else {
                None
            };
            let cwd = ctx.cwd.clone();
            let (edited, d) = run_body_editor(
                &state_dir,
                &cwd,
                ctx.stderr,
                ctx.stderr_is_tty,
                BodyEditorSpec {
                    prompt,
                    kind: "description",
                    operation: "task creation",
                    draft_label: "Task creation",
                },
            )?;
            (edited, Some(d))
        }
    };

    let commit_res = (|| {
        let mut store = TaskStore::open(&opened, &ctx.env)?;
        store.create_task(title, args.value("--topic"), &body, &ctx.sig_env, true)
    })()
    .map_err(CommandError::Message);
    let (_n, id, full_path) =
        finish_draft_result(draft, commit_res, ctx.stderr, ctx.stderr_is_tty)?;
    ctx.stdout_presentation()
        .write_task_result(
            ctx.stdout,
            "Created",
            &id,
            title,
            &full_path.display().to_string(),
        )
        .map_err(io_err)?;
    Ok(())
}

fn cmd_note(
    args: &ParsedArgs,
    ctx: &mut CliContext<'_>,
    is_close: bool,
) -> Result<(), CommandError> {
    let body_input = read_body_input(&ctx.cwd, args, ctx.stdin.as_deref_mut())?;
    let opened = open_repo(ctx)?;
    require_worktree_or_project_root(&opened)?;
    let _ = branch_signatures(&opened, &ctx.env, BRANCH, &ctx.sig_env)?;
    let state_dir = repo_state_dir(&opened.common_dir);

    let (n, prefix, pre_task_prompt) = {
        let store = TaskStore::open(&opened, &ctx.env)?;
        let nums = resolve_task_numbers(args, &store.config.prefix)?;
        let n = nums[0];
        let prefix = store.config.prefix.clone();
        let prompt = if body_input.is_none() {
            if !ctx.stdin_is_tty || !ctx.stderr_is_tty {
                return Err(CommandError::Message(
                    "--body or --body-file is required outside an interactive terminal (use `--body-file -` for stdin)"
                        .to_string(),
                ));
            }
            if is_close {
                // Probe without holding the lock across the editor session.
                let paths = PathFormatter::for_env(&ctx.cwd, &ctx.env);
                check_task_unlocked(&state_dir, &prefix, n, &paths)?;
            }
            let task = store.read_working(n)?;
            let _ = parse_status(&task.content)?;
            let _ = parse_topic(&task.content)?;
            let rel = store.relative_path(&task);
            store.require_clean(&[&rel])?;
            let id = task.id();
            let p = ctx.stderr_presentation();
            Some(format!(
                "{}\nWrite the comment, then save and quit. Leave it empty to cancel.",
                p.task(&id, &task.title, ": "),
            ))
        } else {
            None
        };
        (n, prefix, prompt)
    };

    let (note, draft) = match body_input {
        Some(b) => (b, None),
        None => {
            let action_word = if is_close { "close" } else { "comment" };
            let operation = format!("task {action_word}");
            let draft_label = format!("Task {action_word}");
            let cwd = ctx.cwd.clone();
            let (edited, d) = run_body_editor(
                &state_dir,
                &cwd,
                ctx.stderr,
                ctx.stderr_is_tty,
                BodyEditorSpec {
                    prompt: pre_task_prompt,
                    kind: "comment",
                    operation: &operation,
                    draft_label: &draft_label,
                },
            )?;
            (edited, Some(d))
        }
    };

    let commit_res: Result<Task, CommandError> = (|| {
        // `comment` must never acquire a task lock; `close` acquires it only
        // after the editor exits.
        let _task_lock = if is_close {
            let paths = PathFormatter::for_env(&ctx.cwd, &ctx.env);
            Some(acquire_task_lock(&state_dir, &prefix, n, &paths)?)
        } else {
            None
        };
        // Open and read latest task content after the editor exits so
        // concurrent edits on `refs/heads/tasks` merge/append cleanly.
        let mut store = TaskStore::open(&opened, &ctx.env)?;
        let task = store.read_working(n)?;
        let id = task.id();
        let _ = parse_status(&task.content)?;
        let _ = parse_topic(&task.content)?;

        let mut content = task.content.clone();
        if is_close {
            content = with_status(&content, "closed")?;
        }
        if !note.trim().is_empty() {
            let heading = if is_close { "Closed" } else { "Comment" };
            content = append_note(
                &content,
                heading,
                &note,
                &format_utc_rfc3339(now_unix_secs()),
            );
        }

        if content != task.content {
            let _ = parse_status(&content)?;
            let _ = parse_topic(&content)?;
            let rel = store.relative_path(&task);
            let action = if is_close { "close" } else { "comment" };
            store.commit_task_update(
                &rel,
                content.as_bytes(),
                &format!("chore: {action} {id}"),
                &ctx.sig_env,
            )?;
        }
        Ok(task)
    })();

    let task = finish_draft_result(draft, commit_res, ctx.stderr, ctx.stderr_is_tty)?;
    let verb = if is_close { "Closed" } else { "Commented on" };
    ctx.stdout_presentation()
        .write_task_result(ctx.stdout, verb, &task.id(), &task.title, &task.path)
        .map_err(io_err)?;
    Ok(())
}

fn cmd_edit(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let title_opt = args.value("--title").map(str::trim);
    let body_opt = read_body_input(&ctx.cwd, args, ctx.stdin.as_deref_mut())?;
    if title_opt.is_some() || body_opt.is_some() {
        return cmd_edit_non_interactive(args, ctx, title_opt, body_opt);
    }
    cmd_edit_interactive(args, ctx)
}

fn apply_non_interactive_edits(
    task: &Task,
    config: &RepoConfig,
    title_opt: Option<&str>,
    body_opt: Option<&str>,
) -> Result<(String, String, bool), String> {
    let id = task.id();
    let old_base = task.path.rsplit('/').next().unwrap_or(&task.path);
    let mut title = task.title.clone();
    let mut content = task.content.clone();
    let _ = parse_status(&content)?;
    let _ = validate_task_destination(&content, config)?;
    let mut renaming = false;
    if let Some(new_title) = title_opt {
        content = with_title(&content, &id, new_title)?;
        title = new_title.to_owned();
        renaming = task_filename(&id, new_title) != old_base;
    }
    if let Some(new_body) = body_opt {
        content = with_description(&content, new_body)?;
    }
    Ok((title, content, renaming))
}

fn cmd_edit_non_interactive(
    args: &ParsedArgs,
    ctx: &mut CliContext<'_>,
    title_opt: Option<&str>,
    body_opt: Option<String>,
) -> Result<(), CommandError> {
    if let Some(t) = title_opt {
        if !valid_title(t) {
            return Err(CommandError::Message(
                "title must be nonempty, single-line text without backslashes or U+2215 (∕)"
                    .to_string(),
            ));
        }
    }

    let opened = open_repo(ctx)?;
    require_worktree_or_project_root(&opened)?;
    let _ = branch_signatures(&opened, &ctx.env, BRANCH, &ctx.sig_env)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = nums[0];
    let state_dir = repo_state_dir(&opened.common_dir);

    let task = store.read_working(n)?;
    let old_rel = store.relative_path(&task);
    let (mut title, mut content, mut renaming) =
        match apply_non_interactive_edits(&task, &store.config, title_opt, body_opt.as_deref()) {
            Ok(v) => v,
            Err(err) => {
                if let Err(clean_err) = store.require_clean(&[&old_rel]) {
                    return Err(CommandError::Message(clean_err));
                }
                return Err(CommandError::Message(err));
            }
        };

    let mut active_task = task;
    let mut active_rel = old_rel;
    let _task_lock = if renaming {
        store.require_clean(&[&active_rel])?;
        let id = active_task.id();
        let paths = PathFormatter::for_env(&ctx.cwd, &ctx.env);
        let lock = acquire_task_lock(&state_dir, &store.config.prefix, n, &paths)
            .map_err(|e| format!("rename {id}: {e}"))?;
        store = TaskStore::open(&opened, &ctx.env)?;
        active_task = store.read_working(n)?;
        active_rel = store.relative_path(&active_task);
        let applied = match apply_non_interactive_edits(
            &active_task,
            &store.config,
            title_opt,
            body_opt.as_deref(),
        ) {
            Ok(v) => v,
            Err(err) => {
                if let Err(clean_err) = store.require_clean(&[&active_rel]) {
                    return Err(CommandError::Message(clean_err));
                }
                return Err(CommandError::Message(err));
            }
        };
        title = applied.0;
        content = applied.1;
        renaming = applied.2;
        Some(lock)
    } else {
        None
    };

    let id = active_task.id();
    if !renaming && content == active_task.content {
        store.require_clean(&[&active_rel])?;
        ctx.stdout_presentation()
            .write_task_result(
                ctx.stdout,
                "Unchanged",
                &id,
                &active_task.title,
                &active_task.path,
            )
            .map_err(io_err)?;
        return Ok(());
    }

    let new_path = if renaming {
        let new_base = task_filename(&id, &title);
        store.rename_task(
            &active_task,
            &new_base,
            content.as_bytes(),
            &format!("chore: edit {id}"),
            &ctx.sig_env,
        )?
    } else {
        store.commit_task_update(
            &active_rel,
            content.as_bytes(),
            &format!("chore: edit {id}"),
            &ctx.sig_env,
        )?;
        store.worktree_path.join(&active_rel)
    };
    ctx.stdout_presentation()
        .write_task_result(
            ctx.stdout,
            "Edited",
            &id,
            &title,
            &new_path.display().to_string(),
        )
        .map_err(io_err)?;
    Ok(())
}

fn cmd_edit_interactive(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    require_worktree_or_project_root(&opened)?;
    let _ = branch_signatures(&opened, &ctx.env, BRANCH, &ctx.sig_env)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = nums[0];
    let state_dir = repo_state_dir(&opened.common_dir);

    let task = store.read_working(n)?;
    if !ctx.stdin_is_tty || !ctx.stderr_is_tty {
        return Err(CommandError::Message(
            "`tasks edit` requires an interactive terminal".to_string(),
        ));
    }
    let old_rel = store.relative_path(&task);
    store.require_clean(&[&old_rel])?;
    let original_stat = if store.checked_out {
        Some(fs::symlink_metadata(&task.path).map_err(|e| format!("inspect {}: {e}", task.path))?)
    } else {
        None
    };

    let editor_cmd = resolve_editor_command()?;
    let id = task.id();
    let old_base = task
        .path
        .rsplit('/')
        .next()
        .unwrap_or(&task.path)
        .to_owned();
    let draft = create_editor_draft(
        &state_dir,
        "edit-",
        &old_base,
        task.content.as_bytes(),
        "Task edit",
    )?;

    let p = ctx.stderr_presentation();
    let _ = writeln!(
        ctx.stderr,
        "{} {}. Save and quit to commit; leave unchanged to cancel.",
        p.paint("Editing", "1"),
        p.task(&id, &task.title, " "),
    );
    let _ = ctx.stderr.flush();

    if let Err(err) = run_editor_command(&editor_cmd, &ctx.cwd, &draft.path) {
        return match err {
            EditorRunError::SpawnFailed(msg) => {
                draft.remove();
                Err(CommandError::Message(msg))
            }
            EditorRunError::NonZeroExit(msg) => {
                draft.retain_notice(ctx.stderr, ctx.stderr_is_tty);
                Err(CommandError::Message(msg))
            }
            EditorRunError::Interrupted(sig) => {
                draft.remove();
                Err(CommandError::Interrupted(sig))
            }
        };
    }

    let raw_bytes = match read_regular_file(&draft.path, true) {
        Ok((data, _)) => data,
        Err(e) => {
            draft.retain_notice(ctx.stderr, ctx.stderr_is_tty);
            return Err(CommandError::Message(format!("read edited draft: {e}")));
        }
    };
    if raw_bytes == task.content.as_bytes() {
        draft.remove();
        ctx.stdout_presentation()
            .write_task_result(ctx.stdout, "Unchanged", &id, &task.title, &task.path)
            .map_err(io_err)?;
        return Ok(());
    }

    let commit_res: Result<(String, PathBuf), CommandError> = (|| {
        let edited = String::from_utf8(raw_bytes)
            .map_err(|_| CommandError::Message("edited task must be UTF-8".to_string()))?;
        let edited_title = parse_title_header(&edited, &id)?;
        let _ = parse_status(&edited)?;
        let target = validate_task_destination(&edited, &store.config)?;

        let new_base = task_filename(&id, &edited_title);
        let renaming = new_base != old_base;
        let previous_topic = match parse_topic(&task.content) {
            Ok(Some(t)) => Ok(t),
            Ok(None) => Ok(store.config.default_target_branch.clone()),
            Err(e) => Err(e),
        };
        let changing_topic = previous_topic.as_deref() != Ok(target.as_str());

        let _task_lock = if renaming {
            let paths = PathFormatter::for_env(&ctx.cwd, &ctx.env);
            Some(
                acquire_task_lock(&state_dir, &store.config.prefix, n, &paths)
                    .map_err(|e| format!("rename {id}: {e}"))?,
            )
        } else if changing_topic {
            let paths = PathFormatter::for_env(&ctx.cwd, &ctx.env);
            Some(
                acquire_task_lock(&state_dir, &store.config.prefix, n, &paths)
                    .map_err(|e| format!("change topic: {e}"))?,
            )
        } else {
            None
        };

        let mut fresh_store = TaskStore::open(&opened, &ctx.env)?;
        let _ = validate_task_destination(&edited, &fresh_store.config)?;
        let current = fresh_store.read_working(n)?;
        const CONFLICT_ERR: &str =
            "task changed while the editor was open; reconcile the draft and retry";
        if current.path != task.path || current.content != task.content {
            return Err(CommandError::Message(CONFLICT_ERR.to_string()));
        }
        if fresh_store.checked_out {
            let actual_meta = match fs::symlink_metadata(&task.path) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(CommandError::Message(CONFLICT_ERR.to_string()));
                }
                Err(e) => return Err(CommandError::Message(e.to_string())),
            };
            if let Some(ref orig) = original_stat {
                if !same_file_version(orig, &actual_meta) {
                    return Err(CommandError::Message(CONFLICT_ERR.to_string()));
                }
            }
        }

        let result_path = if renaming {
            fresh_store.rename_task(
                &current,
                &new_base,
                edited.as_bytes(),
                &format!("chore: edit {id}"),
                &ctx.sig_env,
            )?
        } else {
            fresh_store.commit_task_update(
                &old_rel,
                edited.as_bytes(),
                &format!("chore: edit {id}"),
                &ctx.sig_env,
            )?;
            fresh_store.worktree_path.join(&old_rel)
        };
        Ok((edited_title, result_path))
    })();

    let (edited_title, result_path) =
        finish_draft_result(Some(draft), commit_res, ctx.stderr, ctx.stderr_is_tty)?;
    ctx.stdout_presentation()
        .write_task_result(
            ctx.stdout,
            "Edited",
            &id,
            &edited_title,
            &result_path.display().to_string(),
        )
        .map_err(io_err)?;
    Ok(())
}

fn acquire_task_locks(
    state_dir: &Path,
    prefix: &str,
    numbers: &[usize],
    paths: &PathFormatter,
) -> Result<Vec<StateLock>, String> {
    let mut sorted: Vec<usize> = numbers.to_vec();
    sorted.sort_unstable();
    let mut locks = Vec::with_capacity(sorted.len());
    for n in sorted {
        locks.push(acquire_task_lock(state_dir, prefix, n, paths)?);
    }
    Ok(locks)
}

fn read_confirmation_line<'r>(
    stdin: Option<&mut (dyn Read + 'r)>,
) -> Result<Option<String>, String> {
    const MAX_REPLY_BYTES: usize = 4096;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    let Some(reader) = stdin else {
        return Ok(None);
    };
    loop {
        match reader.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => {
                buf.push(byte[0]);
                if byte[0] == b'\n' {
                    return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
                }
                if buf.len() >= MAX_REPLY_BYTES {
                    return Ok(None);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read confirmation: {e}")),
        }
    }
}

fn confirm_archive<'r>(
    stdout: &mut dyn Write,
    stdin: Option<&mut (dyn Read + 'r)>,
    selection: &str,
) -> Result<bool, CommandError> {
    write!(stdout, "Archive {selection}? Type yes to confirm: ").map_err(io_err)?;
    stdout.flush().map_err(io_err)?;
    let reply = read_confirmation_line(stdin)?;
    if reply.as_deref().map(str::trim) != Some("yes") {
        writeln!(stdout, "Archive cancelled; no changes made.").map_err(io_err)?;
        return Ok(false);
    }
    Ok(true)
}

fn cmd_archive(
    args: &ParsedArgs,
    ctx: &mut CliContext<'_>,
    archive: bool,
) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let state_dir = repo_state_dir(&opened.common_dir);

    if archive {
        if let Some(expr) = args.query.as_ref() {
            if !args.positional.is_empty() {
                return Err(CommandError::Usage(
                    "NUMBER and --query are mutually exclusive".to_string(),
                ));
            }
            let tasks = store
                .scan_archive_candidates()
                .map_err(|e| format!("incomplete archive selection: {e}"))?;
            let mut selected = Vec::new();
            let mut updates: HashMap<usize, i64> = HashMap::new();
            {
                let mut matcher = QueryMatcher::new(Some(expr), &store);
                matcher.prefetch(&tasks)?;
                for t in tasks {
                    let (matched, updated_ts) = matcher.matches_with_updated(&t)?;
                    if matched {
                        if let Some(ts) = updated_ts {
                            updates.insert(t.number, ts);
                        }
                        selected.push(t);
                    }
                }
            }
            let plan = store.plan_archive(&selected, &updates)?;
            if selected.is_empty() {
                writeln!(ctx.stdout, "No unarchived tasks match the query.").map_err(io_err)?;
                return Ok(());
            }
            let activity_state = ActivityState::read(&state_dir)?;
            for t in &mut selected {
                t.status = describe_task_activity_in_state(&activity_state, t, false)?.status;
            }
            let heading = format!("Tasks to archive ({}):", selected.len());
            print_task_listing(
                ctx.stdout_presentation(),
                ctx.stdout,
                &store,
                &ctx.env,
                &selected,
                Some(&heading),
            )?;
            if !(ctx.stdin_is_tty && ctx.stdout_is_tty) {
                writeln!(
                    ctx.stdout,
                    "No changes made; confirmation requires a terminal."
                )
                .map_err(io_err)?;
                return Ok(());
            }
            if !confirm_archive(ctx.stdout, ctx.stdin.as_deref_mut(), "these tasks")? {
                return Ok(());
            }
            require_worktree_or_project_root(&opened)?;
            let query_nums: Vec<usize> = selected.iter().map(|t| t.number).collect();
            let paths = PathFormatter::for_env(&ctx.cwd, &ctx.env);
            let _locks = acquire_task_locks(&state_dir, &store.config.prefix, &query_nums, &paths)?;
            let moved = store.archive_planned_tasks(&plan, &ctx.sig_env)?;
            writeln!(ctx.stdout, "Archived {} task(s).", moved.len()).map_err(io_err)?;
            return Ok(());
        }
    }

    if nums.is_empty() {
        return Err(CommandError::Usage(format!(
            "usage: tasks {} NUMBER [NUMBER ...]",
            if archive { "archive" } else { "unarchive" }
        )));
    }
    require_worktree_or_project_root(&opened)?;

    // Explicit numbers normally skip confirmation. Do not let a typo-corrected
    // spelling take that shortcut.
    if archive && args.corrected_from.is_some() {
        if !(ctx.stdin_is_tty && ctx.stdout_is_tty) {
            return Err(CommandError::Message(
                "confirmation requires a terminal; use `tasks archive` explicitly".to_string(),
            ));
        }
        let ids: Vec<String> = nums
            .iter()
            .map(|&n| format_id(&store.config.prefix, n))
            .collect();
        if !confirm_archive(ctx.stdout, ctx.stdin.as_deref_mut(), &ids.join(", "))? {
            return Ok(());
        }
    }

    let _locks = if archive {
        let paths = PathFormatter::for_env(&ctx.cwd, &ctx.env);
        Some(acquire_task_locks(
            &state_dir,
            &store.config.prefix,
            &nums,
            &paths,
        )?)
    } else {
        None
    };
    let moved = store.move_tasks(&nums, archive, &ctx.sig_env)?;
    let verb = if archive { "Archived" } else { "Unarchived" };
    let p = ctx.stdout_presentation();
    for t in &moved {
        p.write_task_result(ctx.stdout, verb, &t.id(), &t.title, &t.path)
            .map_err(io_err)?;
    }
    Ok(())
}

fn artifact_basename(raw_path: &str) -> String {
    let trimmed = raw_path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if raw_path.is_empty() {
            ".".to_string()
        } else {
            "/".to_string()
        };
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

fn print_artifact_paths(
    out: &mut dyn Write,
    is_tty: bool,
    cwd: &Path,
    store: &TaskStore<'_>,
    task: &Task,
    names: &[String],
) -> Result<(), CommandError> {
    let dir = store.worktree_path.join(task.artifact_directory());
    for name in names {
        let full = dir.join(name);
        let rel = path_relative_to(&full, cwd).display().to_string();
        let rendered = if is_tty {
            terminal::without_controls(&terminal::plain(&rel))
        } else {
            rel
        };
        writeln!(out, "{rendered}").map_err(io_err)?;
    }
    Ok(())
}

fn cmd_store(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = nums[0];

    if args.positional.len() == 1 {
        let task = store.read_any(n)?;
        let names = store.artifacts(&task)?;
        return print_artifact_paths(
            ctx.stdout,
            ctx.stdout_is_tty,
            &ctx.cwd,
            &store,
            &task,
            &names,
        );
    }

    require_worktree_or_project_root(&opened)?;
    let _ = branch_signatures(&opened, &ctx.env, BRANCH, &ctx.sig_env)?;
    let task = store.read_working(n)?;
    let existing = store.artifacts(&task)?;

    let inputs = &args.positional[1..];
    let mut names = Vec::with_capacity(inputs.len());
    let mut counts: HashMap<String, usize> = HashMap::with_capacity(inputs.len());
    for raw_path in inputs {
        let base = artifact_basename(raw_path);
        *counts.entry(base.clone()).or_insert(0) += 1;
        names.push(base);
    }

    let mut conflict = false;
    for (raw_path, name) in inputs.iter().zip(names.iter()) {
        let present = store.artifact_present(&task, name, &existing)?;
        if present || counts[name] > 1 {
            conflict = true;
            let _ = writeln!(ctx.stderr, "Colliding input: {raw_path:?}");
        }
    }
    if conflict {
        let _ = writeln!(ctx.stderr, "Stored artifacts for {}:", task.id());
        let _ = print_artifact_paths(
            ctx.stderr,
            ctx.stderr_is_tty,
            &ctx.cwd,
            &store,
            &task,
            &existing,
        );
        return Err(CommandError::Message(
            "artifact filenames collide; rename conflicting files and retry the whole batch"
                .to_string(),
        ));
    }

    let mut files = Vec::with_capacity(inputs.len());
    for (raw_path, name) in inputs.iter().zip(names.iter()) {
        let raw = Path::new(raw_path);
        let full_in = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            ctx.cwd.join(raw)
        };
        let (bytes, _) = match read_regular_file(&full_in, true) {
            Ok(v) => v,
            Err(SafeFsError::NotRegularFile) => {
                return Err(CommandError::Message(format!(
                    "artifact must be a regular file: {raw_path:?}"
                )));
            }
            Err(e) => {
                return Err(CommandError::Message(format!(
                    "read artifact {raw_path:?}: {e}"
                )));
            }
        };
        files.push((name.clone(), bytes));
    }

    let _ = store.store_artifacts(&task, &files, &ctx.sig_env)?;
    print_artifact_paths(
        ctx.stdout,
        ctx.stdout_is_tty,
        &ctx.cwd,
        &store,
        &task,
        &names,
    )
}

fn resolve_worktree_arg(args: &ParsedArgs, cwd: &Path) -> Option<PathBuf> {
    args.value("--worktree").map(|raw| {
        let p = Path::new(raw);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        }
    })
}

fn cmd_worktree(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = nums[0];
    let _task = store.read_for_display(n)?;
    let state_dir = repo_state_dir(&opened.common_dir);
    let saved = workflow::read_task_session(&state_dir, n)?;
    if let Some(checkout) = find_checkout(
        &opened,
        &ctx.cwd,
        &ctx.env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        n,
        None,
        saved.as_ref(),
    )? {
        let rel = path_relative_to(&checkout.work_dir, &ctx.cwd);
        let rel_str = rel.display().to_string();
        let rendered = if ctx.stdout_is_tty {
            terminal::without_controls(&terminal::plain(&rel_str))
        } else {
            rel_str
        };
        writeln!(ctx.stdout, "{rendered}").map_err(io_err)?;
    }
    Ok(())
}

fn cmd_sh(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    if args.passthrough.is_empty() {
        return Err(CommandError::Usage(
            "`tasks sh` expects a task number and a command".to_string(),
        ));
    }
    if args.passthrough[0].is_empty() {
        return Err(CommandError::Usage("command must not be empty".to_string()));
    }
    if let Some(custom) = args.value("--worktree") {
        if custom.is_empty() {
            return Err(CommandError::Usage(
                "--worktree requires a nonempty path".to_string(),
            ));
        }
    }
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = nums[0];
    let task = store.read_for_display(n)?;
    let id = task.id();

    let state_dir = repo_state_dir(&opened.common_dir);
    let lease_path = checkout_use_lock_path(&state_dir, &id);
    let mut checkout_lease = StateLock::try_shared(&lease_path).map_err(|e| match e {
        LockError::Busy => {
            CommandError::Message(format!("checkout cleanup in progress for {id}; retry"))
        }
        other => CommandError::Message(other.to_string()),
    })?;

    let saved = workflow::read_task_session(&state_dir, n)?;
    let source = find_checkout(
        &opened,
        &ctx.cwd,
        &ctx.env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        n,
        args.value("--worktree").map(Path::new),
        saved.as_ref(),
    )?
    .ok_or_else(|| format!("no checkout for {id}"))?;
    let wt_path = source.work_dir;

    // Keep the shared flock alive in the child process even if the launcher
    // dies before waiting or if the command leaves background grandchildren.
    let loan = checkout_lease
        .lend_cloexec()
        .map_err(|e| CommandError::Message(e.to_string()))?;

    match run_interactive_detailed_with_files(&args.passthrough, Some(&wt_path), &[], vec![loan]) {
        InteractiveOutcome::Exited(0) => Ok(()),
        InteractiveOutcome::Exited(code) => Err(CommandError::Exit {
            code,
            message: format!("{:?} exited with status {code}", args.passthrough[0]),
        }),
        InteractiveOutcome::Signaled(sig) => Err(CommandError::Exit {
            code: 128 + sig,
            message: format!("{:?}: {}", args.passthrough[0], signal_name(sig)),
        }),
        InteractiveOutcome::Interrupted(sig) => Err(CommandError::Interrupted(sig)),
        InteractiveOutcome::SpawnError { code, message } => {
            checkout_lease.release();
            Err(CommandError::Exit { code, message })
        }
        InteractiveOutcome::WaitError { message } => Err(CommandError::Exit { code: 1, message }),
    }
}

fn cmd_status(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    if args.flag("--watch") {
        let _ = TaskStore::load_config(&opened)?;
        if !ctx.stdin_is_tty || !ctx.stdout_is_tty || ctx.term.as_deref() == Some("dumb") {
            return Err(CommandError::Message(
                "`tasks status --watch` requires an interactive terminal".to_string(),
            ));
        }
        let user_cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
        let terminal_status = resolve_terminal_status(&user_cfg, ctx)?;
        let mut prog_status = if terminal_status {
            Some(ProgramStatus::new(
                ctx.stdout_is_tty,
                ctx.tmux.as_deref().unwrap_or(""),
                ctx.term.as_deref().unwrap_or(""),
            ))
        } else {
            None
        };
        let pres = ctx.stdout_presentation();
        return watch_status_interactive(
            &ctx.cwd,
            &ctx.env,
            ctx.stdout,
            pres,
            prog_status.as_mut(),
        )
        .map_err(|e| match e {
            WatchError::Interrupted(sig) => CommandError::Interrupted(sig),
            WatchError::Message(msg) => CommandError::Message(msg),
        });
    }
    let store = TaskStore::open(&opened, &ctx.env)?;
    let outcome = build_status_report_with_errors(&opened, &ctx.env, &store);
    let mut errors = outcome.errors;
    if args.flag("--json") {
        let write_res: Result<(), String> = serde_json::to_string_pretty(&outcome.report)
            .map_err(|e| e.to_string())
            .and_then(|json| writeln!(ctx.stdout, "{json}").map_err(|e| e.to_string()))
            .and_then(|()| ctx.stdout.flush().map_err(|e| e.to_string()));
        if let Err(e) = write_res {
            errors.push(e);
        }
        return if errors.is_empty() {
            Ok(())
        } else {
            Err(CommandError::Message(errors.join("\n")))
        };
    }
    let pres = ctx.stdout_presentation();
    let paths = if outcome.report.tasks.is_empty() {
        PathFormatter::default()
    } else {
        PathFormatter::for_env(&ctx.cwd, &ctx.env)
    };
    let has_errors = !errors.is_empty();
    let write_res = render_status_report(
        ctx.stdout,
        &outcome.report,
        &store.config.prefix,
        pres,
        &paths,
        has_errors,
    )
    .and_then(|()| ctx.stdout.flush());
    if let Err(e) = write_res {
        errors.push(e.to_string());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(CommandError::Message(errors.join("\n")))
    }
}

fn cmd_tail(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let state_dir = repo_state_dir(&opened.common_dir);
    let n = if let Some(&num) = nums.first() {
        num
    } else {
        let scanned = store
            .scan(false, false)
            .map_err(|e| format!("cannot infer active task; use `tasks tail NUMBER`: {e}"))?;
        let activity_state = ActivityState::read(&state_dir)?;
        let mut active: Vec<Task> = Vec::new();
        for t in scanned {
            let desc = describe_task_activity_in_state(&activity_state, &t, false)
                .map_err(|e| format!("cannot infer active task; use `tasks tail NUMBER`: {e}"))?;
            if desc.status == "active" {
                active.push(t);
            }
        }
        match active.len() {
            0 => {
                return Err(CommandError::Message(
                    "no active tasks; use `tasks tail NUMBER`".to_string(),
                ));
            }
            1 => active[0].number,
            _ => {
                let ids: Vec<String> = active.iter().map(Task::id).collect();
                return Err(CommandError::Message(format!(
                    "multiple active tasks ({}); use `tasks tail NUMBER`",
                    ids.join(", ")
                )));
            }
        }
    };
    let task = store.read_for_display(n)?;
    let id = task.id();
    let mut rec = workflow::read_task_session(&state_dir, n)?;
    if rec.is_none() {
        if let Some(checkout) = find_checkout(
            &opened,
            &ctx.cwd,
            &ctx.env,
            &store.config.prefix,
            &store.config.task_branch_prefix,
            n,
            None,
            None,
        )? {
            rec = Some(workflow::TaskSessionRecord {
                worktree: checkout.work_dir.to_string_lossy().into_owned(),
                ..Default::default()
            });
        }
    }
    if let Some(ref mut r) = rec {
        if r.session_file.is_empty() && !r.worktree.is_empty() {
            if let Some(legacy_path) = workflow::legacy_session(&state_dir, &r.worktree, n)? {
                r.session_file = legacy_path;
            }
        }
    }
    let Some(rec) = rec.filter(|r| !r.session_file.is_empty()) else {
        return Err(CommandError::Message(format!(
            "no saved Pi session for {id}"
        )));
    };
    let session_path = PathBuf::from(&rec.session_file);
    let wt_path = PathBuf::from(&rec.worktree);
    let (file, identity) =
        open_validated_tail_session(&session_path, &wt_path, rec.session_id.as_deref())?;
    let paths = PathFormatter::for_env(&ctx.cwd, &ctx.env);
    let header = format!(
        "{id}: {}\nFollowing {} (Ctrl-C stops the viewer)",
        task.title,
        paths.format_path(&session_path)
    );
    let _ = writeln!(ctx.stderr, "{}", terminal::plain(&header));
    let _ = ctx.stderr.flush();
    let color = ctx.stdout_color();
    tail_session_file(
        file,
        identity,
        &session_path,
        &wt_path,
        rec.session_id.as_deref(),
        ctx.stdout,
        ctx.stderr,
        color,
        true,
        None,
    )
    .map_err(CommandError::Message)
}

fn cmd_merge(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    require_worktree_or_project_root(&opened)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = if let Some(&num) = nums.first() {
        num
    } else if opened.git_dir == opened.common_dir && opened.repo.is_bare() {
        return Err(CommandError::Message(
            "cannot infer task from current branch; use `tasks merge NUMBER`".to_string(),
        ));
    } else {
        let head = read_head(&opened)?;
        head.branch
            .as_deref()
            .and_then(|b| {
                task_branch_number(&store.config.prefix, &store.config.task_branch_prefix, b)
            })
            .ok_or_else(|| {
                "cannot infer task from current branch; use `tasks merge NUMBER`".to_string()
            })?
    };
    let _ = branch_signatures(&opened, &ctx.env, BRANCH, &ctx.sig_env)?;
    let out_pres = ctx.stdout_presentation();
    let err_pres = ctx.stderr_presentation();
    merge_task_with_presentation_and_cwd(
        &opened,
        &ctx.env,
        &mut store,
        &ctx.cwd,
        n,
        args.value("--worktree").map(Path::new),
        &ctx.sig_env,
        ctx.stdout,
        ctx.stderr,
        out_pres,
        err_pres,
    )?;
    Ok(())
}

fn cmd_pi_or_run(
    args: &ParsedArgs,
    ctx: &mut CliContext<'_>,
    interactive: bool,
) -> Result<(), CommandError> {
    let parallel = args.flag("--parallel");
    let background = args.flag("--background");
    let custom_wt = resolve_worktree_arg(args, &ctx.cwd);
    let opened = open_repo(ctx)?;
    require_worktree_or_project_root(&opened)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let numbers = resolve_task_numbers(args, &store.config.prefix)?;
    if interactive && (!ctx.stdin_is_tty || !ctx.stdout_is_tty) {
        return Err(CommandError::Message(
            "`tasks pi` requires a terminal; use `tasks run` for headless work".to_string(),
        ));
    }
    let user_cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
    let terminal_status = resolve_terminal_status(&user_cfg, ctx)?;
    let no_merge = args.flag("--no-merge");
    let out_pres = ctx.stdout_presentation();
    let err_pres = ctx.stderr_presentation();
    let pi_dirs = PiSessionDirs {
        agent_dir: ctx.pi_coding_agent_dir.as_deref(),
        session_dir: ctx.pi_coding_agent_session_dir.as_deref(),
    };
    if !interactive && background {
        launch_detached_background(
            &ctx.cwd,
            &ctx.env,
            &opened,
            &store,
            &numbers,
            &ctx.sig_env,
            pi_dirs,
            args.value("--model"),
            args.value("--prompt"),
            custom_wt.as_deref(),
            no_merge,
            parallel,
            ctx.stdout,
            out_pres,
        )?;
        return Ok(());
    }
    let mut prog_status = make_program_status(!interactive && terminal_status, ctx);
    if !interactive && parallel && numbers.len() > 1 {
        let interactive_watch =
            ctx.stdin_is_tty && ctx.stdout_is_tty && ctx.term.as_deref() != Some("dumb");
        return launch_parallel_runs_with_stdout_status(
            &ctx.cwd,
            &ctx.env,
            &opened,
            &store,
            &numbers,
            &ctx.sig_env,
            ParallelRunOptions {
                model: args.value("--model"),
                prompt: args.value("--prompt"),
                no_merge,
                pi_dirs,
                interactive_watch,
                presentation: out_pres,
                terminate_grace: PARALLEL_TERMINATE_GRACE,
                install_signals: true,
                build_worker_cmd: None,
                check_pi_on_path: true,
            },
            ctx.stdout,
            Some(&mut prog_status),
        )
        .map_err(|e| match e {
            ParallelError::Interrupted(sig) => CommandError::Interrupted(sig),
            ParallelError::Exit { code, message } => CommandError::Exit { code, message },
        });
    }
    let mut run_res: Result<(), CommandError> = Ok(());
    for n in numbers {
        let status_opt = if interactive {
            None
        } else {
            Some(&mut prog_status)
        };
        if let Err(e) = launch_pi_with_status(
            &opened,
            &ctx.env,
            &mut store,
            &ctx.cwd,
            &user_cfg,
            n,
            interactive,
            args.value("--model"),
            args.value("--prompt"),
            custom_wt.as_deref(),
            no_merge,
            &ctx.sig_env,
            pi_dirs,
            ctx.stdout,
            ctx.stderr,
            out_pres,
            err_pres,
            status_opt,
        ) {
            run_res = Err(e.into());
            break;
        }
    }
    if !interactive {
        prog_status.finish(
            ctx.stdout,
            run_res.is_ok(),
            matches!(run_res, Err(CommandError::Interrupted(_))),
        );
    }
    run_res
}

fn cmd_go(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let title = args.positional[0].trim();
    if !valid_title(title) {
        return Err(CommandError::Message(
            "title must be nonempty, single-line text without backslashes or U+2215 (∕)"
                .to_string(),
        ));
    }
    if let Some(topic) = args.value("--topic") {
        if !valid_topic(topic) {
            return Err(CommandError::Usage(format!(
                "invalid topic branch name {topic:?}"
            )));
        }
    }
    let user_cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
    let terminal_status = resolve_terminal_status(&user_cfg, ctx)?;
    let opened = open_repo(ctx)?;
    require_worktree_or_project_root(&opened)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    if let Some(topic) = args.value("--topic") {
        validate_destination_name(
            topic,
            &store.config.prefix,
            &store.config.task_branch_prefix,
        )
        .map_err(CommandError::Usage)?;
    }
    if find_executable_in_path("pi", std::env::var_os("PATH").as_deref(), &ctx.cwd).is_none() {
        return Err(CommandError::Message(
            "pi executable not found on PATH".to_string(),
        ));
    }
    let (n, id, full_path) = store.create_task(
        title,
        args.value("--topic"),
        "None provided.",
        &ctx.sig_env,
        true,
    )?;
    let out_pres = ctx.stdout_presentation();
    let err_pres = ctx.stderr_presentation();
    out_pres
        .write_task_result(
            ctx.stdout,
            "Created",
            &id,
            title,
            &full_path.display().to_string(),
        )
        .map_err(io_err)?;
    let pi_dirs = PiSessionDirs {
        agent_dir: ctx.pi_coding_agent_dir.as_deref(),
        session_dir: ctx.pi_coding_agent_session_dir.as_deref(),
    };
    if args.flag("--background") {
        launch_detached_background(
            &ctx.cwd,
            &ctx.env,
            &opened,
            &store,
            &[n],
            &ctx.sig_env,
            pi_dirs,
            args.value("--model"),
            args.value("--prompt"),
            None,
            false,
            false,
            ctx.stdout,
            out_pres,
        )?;
        return Ok(());
    }
    let mut prog_status = make_program_status(terminal_status, ctx);
    let res = launch_pi_with_status(
        &opened,
        &ctx.env,
        &mut store,
        &ctx.cwd,
        &user_cfg,
        n,
        false,
        args.value("--model"),
        args.value("--prompt"),
        None,
        false,
        &ctx.sig_env,
        pi_dirs,
        ctx.stdout,
        ctx.stderr,
        out_pres,
        err_pres,
        Some(&mut prog_status),
    )
    .map_err(CommandError::from);
    prog_status.finish(
        ctx.stdout,
        res.is_ok(),
        matches!(res, Err(CommandError::Interrupted(_))),
    );
    res
}

fn cmd_run_detached(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    if args.value("--ready-fd").is_some() {
        return Err(CommandError::Usage(
            "numeric --ready-fd adoption is only permitted at process startup; pass an owned File via CliContext::detached_ready_file"
                .to_string(),
        ));
    }
    let ready_file = ctx
        .detached_ready_file
        .take()
        .ok_or_else(|| CommandError::Usage("--ready-fd is required".to_string()))?;
    let mut reporter = DetachedReadyReporter::from_file(ready_file, String::new());

    let report_early = |reporter: &mut DetachedReadyReporter, err: CommandError| -> CommandError {
        let (code, msg) = match err {
            CommandError::Usage(m) => (2, m),
            CommandError::Message(m) => (1, m),
            CommandError::Interrupted(sig) => {
                (128 + sig, format!("interrupted by {}", signal_name(sig)))
            }
            CommandError::Exit { code, message } => (if code != 0 { code } else { 1 }, message),
        };
        reporter.report_error(code, &msg);
        CommandError::Exit {
            code,
            message: String::new(),
        }
    };

    let opened = match open_repo(ctx) {
        Ok(o) => o,
        Err(e) => return Err(report_early(&mut reporter, CommandError::Message(e))),
    };
    if let Err(e) = require_worktree_or_project_root(&opened) {
        return Err(report_early(&mut reporter, e));
    }
    let mut store = match TaskStore::open(&opened, &ctx.env) {
        Ok(s) => s,
        Err(e) => return Err(report_early(&mut reporter, CommandError::Message(e))),
    };
    let numbers = match resolve_task_numbers(args, &store.config.prefix) {
        Ok(n) => n,
        Err(e) => return Err(report_early(&mut reporter, e)),
    };
    let user_cfg = match load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref()) {
        Ok(c) => c,
        Err(e) => return Err(report_early(&mut reporter, CommandError::Message(e))),
    };
    let custom_wt = resolve_worktree_arg(args, &ctx.cwd);
    run_detached_command(
        &opened,
        &ctx.env,
        &mut store,
        &ctx.cwd,
        &user_cfg,
        reporter,
        &numbers,
        args.value("--model"),
        args.value("--prompt"),
        custom_wt.as_deref(),
        args.flag("--no-merge"),
        &ctx.sig_env,
        PiSessionDirs {
            agent_dir: ctx.pi_coding_agent_dir.as_deref(),
            session_dir: ctx.pi_coding_agent_session_dir.as_deref(),
        },
    )
    .map_err(CommandError::from)
}

fn cmd_cleanup(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let apply = args.flag("--apply");
    if apply {
        require_worktree_or_project_root(&opened)?;
    }
    let config = TaskStore::load_config(&opened).map_err(CommandError::Message)?;
    let nums = resolve_task_numbers(args, &config.prefix)?;
    let filter = nums.first().copied();
    let p = ctx.stdout_presentation();
    let preview_removals = run_cleanup(
        &ctx.cwd,
        &opened,
        &ctx.env,
        &config.prefix,
        &config.task_branch_prefix,
        filter,
        apply,
        &ctx.sig_env,
        ctx.stdout,
        p,
    )
    .map_err(CommandError::Message)?;
    if !apply && preview_removals > 0 && ctx.stderr_is_tty {
        let removal = if preview_removals > 1 {
            "removals"
        } else {
            "removal"
        };
        let _ = writeln!(
            ctx.stderr,
            "Run `tasks cleanup --apply` to perform {removal}."
        );
    }
    Ok(())
}

fn path_relative_to(path: &Path, base: &Path) -> PathBuf {
    let p_abs = canonicalize_best_effort(path);
    let b_abs = canonicalize_best_effort(base);
    let p_comps: Vec<_> = p_abs.components().collect();
    let b_comps: Vec<_> = b_abs.components().collect();
    let mut common = 0;
    while common < p_comps.len() && common < b_comps.len() && p_comps[common] == b_comps[common] {
        common += 1;
    }
    let mut rel = PathBuf::new();
    for _ in common..b_comps.len() {
        rel.push("..");
    }
    for comp in &p_comps[common..] {
        rel.push(comp.as_os_str());
    }
    if rel.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        rel
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn resolve_version_precedence() {
        assert_eq!(
            resolve_version(
                Some("v1.2.3"),
                Some("v1.2.4-0.20260101000000-abcdef123456"),
                "v0.10.0"
            ),
            "v1.2.3"
        );
        assert_eq!(
            resolve_version(
                Some(""),
                Some("v0.10.1-0.20260101000000-abcdef123456"),
                "v0.10.0"
            ),
            "v0.10.1-0.20260101000000-abcdef123456"
        );
        assert_eq!(
            resolve_version(
                None,
                Some("v0.10.1-0.20260101000000-abcdef123456"),
                "v0.10.0"
            ),
            "v0.10.1-0.20260101000000-abcdef123456"
        );
        assert_eq!(resolve_version(None, Some(""), "v0.10.0"), "v0.10.0");
        assert_eq!(resolve_version(None, None, "v0.10.0"), "v0.10.0");
    }

    #[test]
    fn take_startup_detached_ready_fd_strips_valid_and_ignores_invalid() {
        let mut argv = s(&["__run-detached", "--ready-fd=7", "--no-merge", "1"]);
        assert_eq!(take_startup_detached_ready_fd(&mut argv), Some(7));
        assert_eq!(argv, s(&["__run-detached", "--no-merge", "1"]));

        let mut argv_sep = s(&[
            "__run-detached",
            "--prompt=--ready-fd=9",
            "--ready-fd",
            "11",
            "1",
        ]);
        assert_eq!(take_startup_detached_ready_fd(&mut argv_sep), Some(11));
        assert_eq!(
            argv_sep,
            s(&["__run-detached", "--prompt=--ready-fd=9", "1"])
        );

        for unchanged in [
            s(&["run", "1"]),
            s(&["__run-detached", "1"]),
            s(&["__run-detached", "--ready-fd=2", "1"]),
            s(&["__run-detached", "--ready-fd=abc", "1"]),
            s(&["__run-detached", "--ready-fd=7", "--help"]),
            s(&["__run-detached", "--ready-fd=7"]),
        ] {
            let mut copy = unchanged.clone();
            assert_eq!(
                take_startup_detached_ready_fd(&mut copy),
                None,
                "expected None for {unchanged:?}"
            );
            assert_eq!(copy, unchanged);
        }
    }
}
