pub mod args;
pub mod workflow;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::{UserConfig, load_user_config};
use crate::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use crate::inspect::{STATUS_IGNORED, STATUS_WT_NEW, read_head, status_and_index_audit};
use crate::process::{InteractiveOutcome, run_interactive_detailed_with_files, signal_name};
use crate::query::{QueryExpr, QueryRecord, format_utc_rfc3339};
use crate::safe_fs::{read_bounded_regular_file, read_bounded_stream};
use crate::state::{LockError, StateLock, repo_state_dir};
use crate::store::{
    Activity, Task, TaskHistory, TaskStore, append_note, format_id, parse_task_record,
    parse_title_header, task_filename, valid_status, valid_title, valid_topic, with_description,
    with_status, with_title,
};
use crate::tail::{now_unix_secs, open_validated_tail_session, tail_session_file};
use crate::terminal::{self, Presentation, ProgramStatus};
use crate::transactions::SignatureEnv;

use args::{
    AutoCorrect, DETACHED_COMMAND_NAME, ParsedArgs, closest_command, find_command,
    format_command_help, format_general_help, parse_command_args_with_correction,
};
use workflow::{
    ActivityState, HomeAbbreviator, PARALLEL_TERMINATE_GRACE, ParallelError, ParallelRunOptions,
    WatchError, WorkflowError, acquire_task_lock, apply_cleanup, build_status_report,
    checkout_use_lock_path, describe_task_activity, describe_task_activity_in_state,
    edit_in_editor, find_checkout, find_cleanup_candidates, find_executable_in_path,
    launch_detached_background, launch_parallel_runs, launch_pi, merge_task_with_presentation,
    remove_editor_draft, render_status_report, run_detached_command, task_branch_number,
    watch_status_interactive,
};

pub const fn resolve_version<'a>(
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
        let tmux = std::env::var("TMUX").ok();
        let term = std::env::var("TERM").ok();
        let no_color = std::env::var_os("NO_COLOR").map(|v| v.to_string_lossy().into_owned());
        let terminal_status_env = std::env::var("TASKS_TERMINAL_STATUS").ok();
        let stdout_columns = if stdout_is_tty {
            terminal::columns_fd(libc::STDOUT_FILENO)
        } else {
            0
        };
        let stderr_columns = if stderr_is_tty {
            terminal::columns_fd(libc::STDERR_FILENO)
        } else {
            0
        };
        Self {
            cwd,
            env,
            sig_env,
            xdg_config_home,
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

    /// Compute tail ANSI coloring using `NO_COLOR` presence (`ctx.no_color.is_none()`),
    /// matching Go `streams.color(streams.Out)` and `terminal::color_enabled`.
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
        ctx.stderr_is_tty,
        ctx.tmux.as_deref().unwrap_or(""),
        ctx.term.as_deref().unwrap_or(""),
    )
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
                reraise_signal(sig)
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
            reraise_signal(sig)
        }
        Err(CommandError::Exit { code, message }) => {
            if !message.is_empty() {
                ctx.write_error(&message);
            }
            code
        }
    }
}

fn reraise_signal(sig: i32) -> i32 {
    if sig > 0 {
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, sig);
            libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::raise(sig);
        }
    }
    128 + sig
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
            WorkflowError::Reported => Self::Exit {
                code: 1,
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

fn require_implementation_worktree(opened: &OpenedRepository) -> Result<(), CommandError> {
    if opened.work_dir.is_none() {
        return Err(CommandError::Message(
            "run task commands from an implementation worktree".to_string(),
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
    if let Some(b) = body {
        return Ok(Some(b.to_owned()));
    }
    if let Some(bf) = body_file {
        if bf == "-" {
            let mut buf = String::new();
            if let Some(reader) = stdin {
                reader
                    .read_to_string(&mut buf)
                    .map_err(|e| format!("read stdin: {e}"))?;
            } else {
                io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| format!("read stdin: {e}"))?;
            }
            return Ok(Some(buf));
        }
        let raw_path = Path::new(bf);
        let path = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            cwd.join(raw_path)
        };
        let bytes = read_bounded_stream(&path, 8 << 20)
            .map_err(|e| format!("read --body-file {bf:?}: {e}"))?;
        let text =
            String::from_utf8(bytes).map_err(|_| format!("--body-file {bf:?} must be UTF-8"))?;
        return Ok(Some(text));
    }
    Ok(None)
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
                updated_unix_secs: 0,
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
            updated_unix_secs: 0,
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
        let activity_state = ActivityState::read(&state_dir);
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
        for cand in candidates {
            if !matcher.matches(&cand.task)? {
                continue;
            }
            let mut t = cand.task;
            t.status = cand.effective_status;
            if opts.verbose {
                if let Some(rec) = cand.record {
                    let wt = if rec.worktree.is_empty() {
                        String::new()
                    } else {
                        path_relative_to(Path::new(&rec.worktree), rel_base)
                            .display()
                            .to_string()
                    };
                    if !wt.is_empty() || !rec.session_file.is_empty() || rec.session_id.is_some() {
                        t.activity.push(Activity {
                            worktree: wt,
                            session_id: rec.session_id,
                            session: rec.session_file,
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
    require_implementation_worktree(&opened)?;
    let wt_path = TaskStore::ensure_checkout(&opened, &ctx.env)?;
    let disp = wt_path.display().to_string();
    writeln!(ctx.stdout, "{}", ctx.stdout_presentation().inline(&disp)).map_err(io_err)?;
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
        let mut cmd = Command::new(&glow);
        cmd.arg("-")
            .current_dir(&ctx.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());

        match cmd.spawn() {
            Ok(mut child) => {
                let write_err = child
                    .stdin
                    .take()
                    .and_then(|mut stdin| stdin.write_all(sanitized.as_bytes()).err())
                    .filter(|e| e.kind() != io::ErrorKind::BrokenPipe);

                match child.wait() {
                    Ok(status) => {
                        if status.success() && write_err.is_none() {
                            return Ok(());
                        }
                        if let Some(sig) = status.signal() {
                            if sig == libc::SIGINT || sig == libc::SIGTERM {
                                return Err(CommandError::Interrupted(sig));
                            }
                        }
                        let detail = if !status.success() {
                            if let Some(code) = status.code() {
                                format!("exit status {code}")
                            } else if let Some(sig) = status.signal() {
                                format!("signal {sig}")
                            } else {
                                "unknown error".to_string()
                            }
                        } else if let Some(err) = write_err {
                            err.to_string()
                        } else {
                            "unknown error".to_string()
                        };
                        let err_text = ctx.stderr_text(&detail);
                        let _ = writeln!(
                            ctx.stderr,
                            "tasks: glow failed ({err_text}); showing raw Markdown"
                        );
                    }
                    Err(e) => {
                        let err_text = ctx.stderr_text(&e.to_string());
                        let _ = writeln!(
                            ctx.stderr,
                            "tasks: glow failed ({err_text}); showing raw Markdown"
                        );
                    }
                }
            }
            Err(e) => {
                let err_text = ctx.stderr_text(&e.to_string());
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
            return Err(CommandError::Message(format!(
                "invalid topic branch name {topic:?}"
            )));
        }
    }

    let opened = open_repo(ctx)?;
    require_implementation_worktree(&opened)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let body = match read_body_input(&ctx.cwd, args, ctx.stdin.as_deref_mut())? {
        Some(b) => b,
        None => {
            if !ctx.stdin_is_tty || !ctx.stderr_is_tty {
                return Err(CommandError::Message(
                    "--body or --body-file is required outside an interactive terminal (use `--body-file -` for stdin)"
                        .to_string(),
                ));
            }
            if !ctx.stdout_is_tty {
                let p = ctx.stderr_presentation();
                let _ = writeln!(
                    ctx.stderr,
                    "{} {}\nWrite the description, then save and quit. Leave it empty to cancel.",
                    p.paint("Creating task:", "1"),
                    p.paint(title, "3"),
                );
            }
            let (edited, draft) = edit_in_editor("", "create")?;
            remove_editor_draft(&draft);
            if edited.trim().is_empty() {
                return Err(CommandError::Message(
                    "empty description; task creation cancelled".to_string(),
                ));
            }
            edited
        }
    };

    let (_n, id, full_path) =
        store.create_task(title, args.value("--topic"), &body, &ctx.sig_env, true)?;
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
    let opened = open_repo(ctx)?;
    require_implementation_worktree(&opened)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = nums[0];

    let body_input = read_body_input(&ctx.cwd, args, ctx.stdin.as_deref_mut())?;
    if body_input.is_none() && (!ctx.stdin_is_tty || !ctx.stderr_is_tty) {
        return Err(CommandError::Message(
            "--body or --body-file is required outside an interactive terminal (use `--body-file -` for stdin)"
                .to_string(),
        ));
    }

    let state_dir = repo_state_dir(&opened.common_dir);
    let _task_lock = acquire_task_lock(&state_dir, &store.config.prefix, n)?;
    let task = store.read(n)?;
    let id = task.id();

    let note = match body_input {
        Some(b) => b,
        None => {
            let p = ctx.stderr_presentation();
            let _ = writeln!(
                ctx.stderr,
                "{}\nWrite the comment, then save and quit. Leave it empty to cancel.",
                p.task(&id, &task.title, ": "),
            );
            let action_word = if is_close { "close" } else { "comment" };
            let (edited, draft) = edit_in_editor("", action_word)?;
            remove_editor_draft(&draft);
            if edited.trim().is_empty() {
                return Err(CommandError::Message(format!(
                    "empty comment; task {action_word} cancelled"
                )));
            }
            edited
        }
    };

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
        let rel = store.relative_path(&task);
        let action = if is_close { "close" } else { "comment" };
        store.commit_task_update(
            &rel,
            content.as_bytes(),
            &format!("chore: {action} {id}"),
            &ctx.sig_env,
        )?;
    }

    let verb = if is_close { "Closed" } else { "Commented on" };
    ctx.stdout_presentation()
        .write_task_result(ctx.stdout, verb, &id, &task.title, &task.path)
        .map_err(io_err)?;
    Ok(())
}

fn cmd_edit(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    require_implementation_worktree(&opened)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = nums[0];
    let state_dir = repo_state_dir(&opened.common_dir);
    let _task_lock = acquire_task_lock(&state_dir, &store.config.prefix, n)?;
    let task = store.read(n)?;
    let id = task.id();
    let old_rel = store.relative_path(&task);

    let title_opt = args.value("--title").map(str::trim);
    let body_opt = read_body_input(&ctx.cwd, args, ctx.stdin.as_deref_mut())?;

    let (new_content, new_title) = if title_opt.is_some() || body_opt.is_some() {
        let mut content = task.content.clone();
        let mut final_title = task.title.clone();
        if let Some(t) = title_opt {
            content = with_title(&content, &id, t)?;
            final_title = t.to_owned();
        }
        if let Some(b) = body_opt {
            content = with_description(&content, &b)?;
        }
        (content, final_title)
    } else {
        if !ctx.stdin_is_tty || !ctx.stderr_is_tty {
            return Err(CommandError::Message(
                "`tasks edit` requires an interactive terminal".to_string(),
            ));
        }
        let p = ctx.stderr_presentation();
        let _ = writeln!(
            ctx.stderr,
            "{} {}. Save and quit to commit; leave unchanged to cancel.",
            p.paint("Editing", "1"),
            p.task(&id, &task.title, " "),
        );
        let (edited, draft) = edit_in_editor(&task.content, &id.to_ascii_lowercase())?;
        if edited == task.content {
            remove_editor_draft(&draft);
            ctx.stdout_presentation()
                .write_task_result(ctx.stdout, "Unchanged", &id, &task.title, &task.path)
                .map_err(io_err)?;
            return Ok(());
        }
        let parsed_title = parse_title_header(&edited, &id)
            .map_err(|e| format!("{e}; draft preserved at {}", draft.display()))?;
        let new_base = task_filename(&id, &parsed_title);
        if let Err(e) = parse_task_record(&edited, &id, &new_base) {
            return Err(CommandError::Message(format!(
                "{e}; draft preserved at {}",
                draft.display()
            )));
        }
        remove_editor_draft(&draft);
        (edited, parsed_title)
    };

    let new_base = task_filename(&id, &new_title);
    let new_rel = if task.archived {
        format!("{}/{new_base}", crate::store::archive_bucket(task.number))
    } else {
        new_base
    };
    if new_rel == old_rel && new_content == task.content {
        ctx.stdout_presentation()
            .write_task_result(ctx.stdout, "Unchanged", &id, &task.title, &task.path)
            .map_err(io_err)?;
        return Ok(());
    }
    let new_path = if new_rel != old_rel {
        store.rename_task(
            &task,
            &new_rel,
            new_content.as_bytes(),
            &format!("chore: edit {id}"),
            &ctx.sig_env,
        )?
    } else {
        store.commit_task_update(
            &new_rel,
            new_content.as_bytes(),
            &format!("chore: edit {id}"),
            &ctx.sig_env,
        )?;
        store.worktree_path.join(&new_rel)
    };
    ctx.stdout_presentation()
        .write_task_result(
            ctx.stdout,
            "Edited",
            &id,
            &new_title,
            &new_path.display().to_string(),
        )
        .map_err(io_err)?;
    Ok(())
}

fn acquire_task_locks(
    state_dir: &Path,
    prefix: &str,
    numbers: &[usize],
) -> Result<Vec<StateLock>, String> {
    let mut sorted: Vec<usize> = numbers.to_vec();
    sorted.sort_unstable();
    let mut locks = Vec::with_capacity(sorted.len());
    for n in sorted {
        locks.push(acquire_task_lock(state_dir, prefix, n)?);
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
            for t in &mut selected {
                t.status = describe_task_activity(&state_dir, t, false)?.status;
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
            require_implementation_worktree(&opened)?;
            let query_nums: Vec<usize> = selected.iter().map(|t| t.number).collect();
            let _locks = acquire_task_locks(&state_dir, &store.config.prefix, &query_nums)?;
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
    require_implementation_worktree(&opened)?;

    // Explicit numbers normally skip confirmation. Do not let a typo-corrected
    // spelling take that shortcut (matches Go `internal/cli/command_archive.go`).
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
        Some(acquire_task_locks(&state_dir, &store.config.prefix, &nums)?)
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

fn cmd_store(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = nums[0];
    let task = store.read(n)?;
    let p = ctx.stdout_presentation();

    if args.positional.len() == 1 {
        for name in store.artifacts(&task)? {
            let full = store
                .worktree_path
                .join(task.artifact_directory())
                .join(&name);
            let rel = path_relative_to(&full, &ctx.cwd);
            writeln!(ctx.stdout, "{}", p.inline(&rel.display().to_string())).map_err(io_err)?;
        }
        return Ok(());
    }

    require_implementation_worktree(&opened)?;
    let mut files = Vec::new();
    for raw_path in &args.positional[1..] {
        let raw = Path::new(raw_path);
        let full_in = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            ctx.cwd.join(raw)
        };
        let name = raw
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("invalid artifact path {raw_path:?}"))?
            .to_owned();
        let (bytes, _) = read_bounded_regular_file(&full_in, false, 16 << 20)
            .map_err(|e| format!("read artifact {raw_path:?}: {e}"))?;
        files.push((name, bytes));
    }

    let stored = store.store_artifacts(&task, &files, &ctx.sig_env)?;
    for rel in stored {
        let full = store.worktree_path.join(&rel);
        let disp = path_relative_to(&full, &ctx.cwd);
        writeln!(ctx.stdout, "{}", p.inline(&disp.display().to_string())).map_err(io_err)?;
    }
    Ok(())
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
        n,
        args.value("--worktree").map(Path::new),
        saved.as_ref(),
    )?
    .ok_or_else(|| format!("no checkout for {id}"))?;
    let wt_path = source.work_dir;

    // Keep the shared flock alive in the child process even if the launcher
    // dies before waiting or if the command leaves background grandchildren.
    let loan = checkout_lease
        .lend()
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
    if args.flag("--watch") {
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
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let report = build_status_report(&opened, &ctx.env, &store)?;
    if args.flag("--json") {
        let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        writeln!(ctx.stdout, "{json}").map_err(io_err)?;
        return Ok(());
    }
    let pres = ctx.stdout_presentation();
    let home = if report.tasks.is_empty() {
        HomeAbbreviator::default()
    } else {
        HomeAbbreviator::new(ctx.env.home.as_deref())
    };
    render_status_report(ctx.stdout, &report, &store.config.prefix, pres, &home).map_err(io_err)?;
    Ok(())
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
        let mut active: Vec<Task> = Vec::new();
        for t in scanned {
            let desc = describe_task_activity(&state_dir, &t, false)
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
    let task = store.read(n)?;
    let id = task.id();
    let mut rec = workflow::read_task_session(&state_dir, n)?;
    if rec.is_none() {
        if let Some(checkout) = find_checkout(
            &opened,
            &ctx.cwd,
            &ctx.env,
            &store.config.prefix,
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
    let header = format!(
        "{id}: {}\nFollowing {} (Ctrl-C stops the viewer)",
        task.title,
        session_path.display()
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
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let n = if let Some(&num) = nums.first() {
        num
    } else {
        let head = read_head(&opened)?;
        head.branch
            .as_deref()
            .and_then(|b| task_branch_number(&store.config.prefix, b))
            .ok_or_else(|| "pass NUMBER when not on a task branch".to_string())?
    };
    let custom_wt = resolve_worktree_arg(args, &ctx.cwd);
    let out_pres = ctx.stdout_presentation();
    let err_pres = ctx.stderr_presentation();
    merge_task_with_presentation(
        &opened,
        &ctx.env,
        &mut store,
        n,
        custom_wt.as_deref(),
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
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let numbers = resolve_task_numbers(args, &store.config.prefix)?;
    let user_cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
    let terminal_status = resolve_terminal_status(&user_cfg, ctx)?;
    let no_merge = args.flag("--no-merge");
    let out_pres = ctx.stdout_presentation();
    let err_pres = ctx.stderr_presentation();
    if !interactive && background {
        launch_detached_background(
            &ctx.cwd,
            &opened,
            &store,
            &numbers,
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
        return launch_parallel_runs(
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
                interactive_watch,
                presentation: out_pres,
                terminate_grace: PARALLEL_TERMINATE_GRACE,
                install_signals: true,
                build_worker_cmd: None,
                check_pi_on_path: true,
            },
            ctx.stdout,
            Some((&mut prog_status, ctx.stderr)),
        )
        .map_err(|e| match e {
            ParallelError::Interrupted(sig) => CommandError::Interrupted(sig),
            ParallelError::Exit { code, message } => CommandError::Exit { code, message },
        });
    }
    if !interactive {
        prog_status.working(ctx.stderr);
    }
    let mut run_res: Result<(), CommandError> = Ok(());
    for n in numbers {
        if let Err(e) = launch_pi(
            &opened,
            &ctx.env,
            &mut store,
            &user_cfg,
            n,
            interactive,
            args.value("--model"),
            args.value("--prompt"),
            custom_wt.as_deref(),
            no_merge,
            &ctx.sig_env,
            ctx.stdout,
            ctx.stderr,
            out_pres,
            err_pres,
        ) {
            run_res = Err(e.into());
            break;
        }
    }
    if !interactive {
        prog_status.finish(
            ctx.stderr,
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
            return Err(CommandError::Message(format!(
                "invalid topic branch name {topic:?}"
            )));
        }
        if topic.to_ascii_lowercase().starts_with("task/") {
            return Err(CommandError::Message(format!(
                "topic {topic:?} is in the reserved task/ branch namespace"
            )));
        }
    }
    let user_cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
    let terminal_status = resolve_terminal_status(&user_cfg, ctx)?;
    let opened = open_repo(ctx)?;
    require_implementation_worktree(&opened)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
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
    if args.flag("--background") {
        launch_detached_background(
            &ctx.cwd,
            &opened,
            &store,
            &[n],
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
    prog_status.working(ctx.stderr);
    let res = launch_pi(
        &opened,
        &ctx.env,
        &mut store,
        &user_cfg,
        n,
        false,
        args.value("--model"),
        args.value("--prompt"),
        None,
        false,
        &ctx.sig_env,
        ctx.stdout,
        ctx.stderr,
        out_pres,
        err_pres,
    )
    .map_err(CommandError::from);
    prog_status.finish(ctx.stderr, res.is_ok(), false);
    res
}

fn cmd_run_detached(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let ready_fd: i32 = args
        .value("--ready-fd")
        .ok_or_else(|| CommandError::Usage("--ready-fd is required".to_string()))?
        .parse()
        .map_err(|_| CommandError::Usage("invalid --ready-fd value".to_string()))?;
    if ready_fd < 3 {
        return Err(CommandError::Usage(format!(
            "invalid --ready-fd value: {ready_fd}"
        )));
    }
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let numbers = resolve_task_numbers(args, &store.config.prefix)?;
    let user_cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
    let custom_wt = resolve_worktree_arg(args, &ctx.cwd);
    run_detached_command(
        &opened,
        &ctx.env,
        &mut store,
        &user_cfg,
        ready_fd,
        &numbers,
        args.value("--model"),
        args.value("--prompt"),
        custom_wt.as_deref(),
        args.flag("--no-merge"),
        &ctx.sig_env,
    )
    .map_err(CommandError::from)
}

fn cmd_cleanup(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let nums = resolve_task_numbers(args, &store.config.prefix)?;
    let filter = nums.first().copied();
    let candidates = find_cleanup_candidates(&opened, &ctx.env, &store, filter)?;
    if args.flag("--apply") {
        return apply_cleanup(
            &ctx.cwd,
            &opened,
            &ctx.env,
            &candidates,
            &ctx.sig_env,
            ctx.stdout,
        )
        .map_err(CommandError::Message);
    }
    let p = ctx.stdout_presentation();
    let mut preview_removals = 0usize;
    for c in &candidates {
        if let Some((_, ref wt)) = c.worktree {
            let disp = wt.display().to_string();
            writeln!(ctx.stdout, "Would remove {}", p.inline(&disp)).map_err(io_err)?;
            preview_removals += 1;
        }
    }
    for c in &candidates {
        let short = c.branch.strip_prefix("refs/heads/").unwrap_or(&c.branch);
        let label = format!("branch {short}");
        writeln!(ctx.stdout, "Would remove {}", p.inline(&label)).map_err(io_err)?;
        preview_removals += 1;
    }
    if preview_removals > 0 && ctx.stderr_is_tty {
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
    let p_abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let b_abs = fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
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
