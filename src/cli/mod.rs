pub mod args;
mod exec;
mod mutate;
mod read;
pub mod workflow;

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use crate::config::{UserConfig, load_user_config};
use crate::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use crate::store::format_id;
use crate::tail::now_unix_secs;
use crate::terminal::{self, Presentation, ProgramStatus};
use crate::transactions::SignatureEnv;

use args::{
    AutoCorrect, DETACHED_COMMAND_NAME, OptKind, ParsedArgs, closest_command, find_command,
    format_command_help, format_general_help, parse_command_args_with_correction,
};

pub use crate::sys::adopt_inherited_fd as adopt_inherited_ready_fd;
use workflow::{WorkflowError, canonicalize_best_effort};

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

    pub(crate) fn stdout_presentation(&self) -> Presentation {
        Presentation::new(
            self.stdout_is_tty,
            self.no_color.as_deref(),
            self.term.as_deref(),
            self.stdout_columns,
        )
    }

    pub(crate) fn stderr_presentation(&self) -> Presentation {
        Presentation::new(
            self.stderr_is_tty,
            self.no_color.as_deref(),
            self.term.as_deref(),
            self.stderr_columns,
        )
    }

    /// Compute tail ANSI coloring using `NO_COLOR` presence (`ctx.no_color.is_none()`).
    pub(crate) fn stdout_color(&self) -> bool {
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
        return match read::cmd_bare_recent(ctx) {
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
        "init" => mutate::cmd_init(ctx),
        "list" => read::cmd_list(args, ctx, None),
        "search" => {
            let pattern = args.positional[0].clone();
            read::cmd_list(args, ctx, Some(&pattern))
        }
        "check" => read::cmd_check(ctx),
        "create" => mutate::cmd_create(args, ctx),
        "comment" => mutate::cmd_note(args, ctx, false),
        "close" => mutate::cmd_note(args, ctx, true),
        "edit" => mutate::cmd_edit(args, ctx),
        "archive" => mutate::cmd_archive(args, ctx, true),
        "unarchive" => mutate::cmd_archive(args, ctx, false),
        "store" => mutate::cmd_store(args, ctx),
        "worktree" => exec::cmd_worktree(args, ctx),
        "tail" => exec::cmd_tail(args, ctx),
        "cleanup" => exec::cmd_cleanup(args, ctx),
        "show" => read::cmd_show(args, ctx),
        "sh" => exec::cmd_sh(args, ctx),
        "merge" => exec::cmd_merge(args, ctx),
        "status" | "st" => exec::cmd_status(args, ctx),
        "stop" => exec::cmd_stop(args, ctx),
        "pi" => exec::cmd_pi_or_run(args, ctx, true),
        "run" => exec::cmd_pi_or_run(args, ctx, false),
        "go" => exec::cmd_go(args, ctx),
        DETACHED_COMMAND_NAME => exec::cmd_run_detached(args, ctx),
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
