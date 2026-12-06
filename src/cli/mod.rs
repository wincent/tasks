pub mod args;
pub mod workflow;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::{UserConfig, load_user_config};
use crate::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use crate::inspect::{
    STATUS_IGNORED, STATUS_WT_NEW, read_head, reference_exact, status_and_index_audit,
};
use crate::process::{InteractiveOutcome, run_interactive_detailed};
use crate::query::{QueryRecord, format_utc_rfc3339, parse_query};
use crate::safe_fs::read_bounded_regular_file;
use crate::state::{LockError, StateLock, repo_state_dir};
use crate::store::{
    Activity, Task, TaskStore, append_note, format_id, format_new_task, parse_number,
    parse_task_record, parse_title_header, task_filename, valid_status, valid_title, valid_topic,
    with_description, with_status, with_title,
};
use crate::tail::{now_unix_secs, tail_session_file};
use crate::terminal::{self, Presentation, ProgramStatus};
use crate::transactions::SignatureEnv;

use args::{
    ParsedArgs, closest_command, find_command, format_command_help, format_general_help,
    parse_command_args,
};
use workflow::{
    WorkflowError, abbreviate_home, apply_cleanup, build_status_report, checkout_use_lock_path,
    describe_task_activity, edit_in_editor, find_cleanup_candidates, find_task_worktree,
    launch_background_run, launch_parallel_runs, launch_pi, merge_task_with_presentation,
    remove_editor_draft, task_branch_number, watch_status_loop_with_status,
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
        let no_color = std::env::var("NO_COLOR").ok();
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

    fn sanitize(&self, s: &str) -> String {
        if self.stdout_is_tty {
            terminal::plain(s)
        } else {
            s.to_owned()
        }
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
            Ok(()) => 0,
            Err(e) => {
                let _ = writeln!(ctx.stderr, "tasks: {}", terminal::plain(&e));
                1
            }
        };
    }

    let first = argv[0].as_str();
    if first == "-h" || first == "--help" {
        let _ = write!(ctx.stdout, "{}", format_general_help());
        return 0;
    }
    if first == "--version" {
        let _ = writeln!(ctx.stdout, "{VERSION}");
        return 0;
    }

    let Some(spec) = find_command(first) else {
        if let Some(closest) = closest_command(first) {
            let _ = writeln!(
                ctx.stderr,
                "tasks: subcommand `{}` does not exist; did you mean `{}`?",
                terminal::plain(first),
                closest.name
            );
        } else {
            let _ = writeln!(
                ctx.stderr,
                "tasks: unknown command: {}",
                terminal::plain(first)
            );
        }
        return 2;
    };

    let parsed = match parse_command_args(spec, &argv[1..]) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(ctx.stderr, "tasks: {}", terminal::plain(&e));
            return 2;
        }
    };

    if parsed.help {
        let _ = write!(ctx.stdout, "{}", format_command_help(spec));
        return 0;
    }

    let result = dispatch(spec.name, &parsed, ctx);

    match result {
        Ok(()) => 0,
        Err(CommandError::Message(e)) => {
            let _ = writeln!(ctx.stderr, "tasks: {}", terminal::plain(&e));
            1
        }
        Err(CommandError::Interrupted(sig)) => 128 + sig,
        Err(CommandError::Exit { code, message }) => {
            if !message.is_empty() {
                let _ = writeln!(ctx.stderr, "tasks: {}", terminal::plain(&message));
            }
            code
        }
    }
}

enum CommandError {
    Message(String),
    Interrupted(i32),
    Exit { code: i32, message: String },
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
        "show" => cmd_show(args, ctx),
        "sh" => cmd_sh(args, ctx),
        "merge" => cmd_merge(args, ctx),
        "pi" => cmd_pi_or_run(args, ctx, true),
        "run" => cmd_pi_or_run(args, ctx, false),
        "go" => cmd_go(args, ctx),
        _ => dispatch_command(name, args, ctx).map_err(CommandError::Message),
    }
}

fn dispatch_command(name: &str, args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), String> {
    match name {
        "version" => {
            let _ = writeln!(ctx.stdout, "{VERSION}");
            Ok(())
        }
        "help" => {
            if let Some(cmd) = args.positional.first() {
                let spec = find_command(cmd).ok_or_else(|| format!("unknown command: {cmd}"))?;
                let _ = write!(ctx.stdout, "{}", format_command_help(spec));
            } else {
                let _ = write!(ctx.stdout, "{}", format_general_help());
            }
            Ok(())
        }
        "config" => {
            let cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
            let formatted = cfg.format_yaml();
            if !formatted.is_empty() {
                let _ = write!(ctx.stdout, "{formatted}");
            }
            Ok(())
        }
        "init" => cmd_init(args, ctx),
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
        "status" | "st" => cmd_status(args, ctx),
        "tail" => cmd_tail(args, ctx),
        "cleanup" => cmd_cleanup(args, ctx),
        _ => Err(format!("unknown command: {name}")),
    }
}

fn open_repo(ctx: &CliContext<'_>) -> Result<OpenedRepository, String> {
    open_fail_closed(&ctx.cwd, &ctx.env, &OpenHooks::default())
}

fn parse_task_arg(raw: &str, expected_prefix: &str) -> Result<usize, String> {
    let (pref_opt, num) = parse_number(raw)?;
    if let Some(pref) = pref_opt {
        if pref != expected_prefix {
            return Err(format!(
                "prefix {pref:?} does not match repository prefix {expected_prefix:?}"
            ));
        }
    }
    Ok(num)
}

fn read_body_input<'r>(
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
        let (bytes, _) = read_bounded_regular_file(Path::new(bf), false, 8 << 20)
            .map_err(|e| format!("read --body-file {bf:?}: {e}"))?;
        let text =
            String::from_utf8(bytes).map_err(|_| format!("--body-file {bf:?} must be UTF-8"))?;
        return Ok(Some(text));
    }
    Ok(None)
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
        if let Ok(wt) = open_fail_closed(&store.worktree_path, env, &OpenHooks::default()) {
            let rel_paths: Vec<String> = selected.iter().map(|t| store.relative_path(t)).collect();
            let path_refs: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
            if let Ok((changes, _)) = status_and_index_audit(&wt, true, Some(&path_refs)) {
                for change in changes {
                    let marker = if change.status & (STATUS_WT_NEW | STATUS_IGNORED) != 0 {
                        "?"
                    } else {
                        "M"
                    };
                    markers.insert(change.path, marker);
                }
            }
        }
    }

    if let Some(h) = heading {
        if !h.is_empty() {
            let _ = writeln!(out, "{h}");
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
            suffix.push(' ');
            suffix.push_str(&p.paint("(archived)", "2"));
        }
        let rel = store.relative_path(t);
        if let Some(marker) = markers.get(&rel) {
            suffix.push_str(" (");
            suffix.push_str(&p.change_marker(marker));
            suffix.push(')');
        }
        let _ = writeln!(
            out,
            "{}{after_id}{}{after_status}{}{suffix}",
            p.paint(&id, "4"),
            p.status(&t.status),
            p.paint(&t.title, "3"),
        );
        for act in &t.activity {
            let mut act_suffix = String::new();
            if !act.session.is_empty() {
                act_suffix = format!("; Pi session: {}", p.inline(&act.session));
            } else if let Some(ref sid) = act.session_id {
                act_suffix = format!("; Pi session: {}", p.inline(sid));
            }
            let _ = writeln!(out, "  Worktree: {}{act_suffix}", p.inline(&act.worktree));
        }
    }
    Ok(())
}

fn cmd_bare_recent(ctx: &mut CliContext<'_>) -> Result<(), String> {
    if let Ok(opened) = open_repo(ctx) {
        if let Ok(store) = TaskStore::open(&opened, &ctx.env) {
            let state_dir = repo_state_dir(&opened.common_dir);
            if let Ok(mut tasks) = store.scan(false, false) {
                for t in &mut tasks {
                    if let Ok(described) = describe_task_activity(&state_dir, t, false) {
                        t.status = described.status;
                    }
                }
                tasks.sort_by_key(|t| std::cmp::Reverse(t.number));
                tasks.truncate(10);
                let p = ctx.stdout_presentation();
                let heading = p.paint("Recent tasks:", "1");
                print_task_listing(p, ctx.stdout, &store, &ctx.env, &tasks, Some(&heading))?;
                if tasks.is_empty() {
                    let _ = writeln!(
                        ctx.stdout,
                        "No tasks yet. Create one with: `tasks create \"Task title\"`"
                    );
                }
                let _ = writeln!(ctx.stdout);
            }
        }
    }
    let _ = write!(ctx.stdout, "{}", format_general_help());
    Ok(())
}

fn cmd_init(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), String> {
    let opened = open_repo(ctx)?;
    if reference_exact(&opened, crate::store::BRANCH).is_ok() {
        let wt_path = TaskStore::ensure_checkout(&opened, &ctx.env)?;
        let _ = writeln!(ctx.stdout, "Initialized tasks at {}", wt_path.display());
        return Ok(());
    }
    let prefix = args.value("--prefix").ok_or_else(|| {
        "tasks branch is missing; pass --prefix YOURPREFIX (or commit .tasks.yml on orphan refs/heads/tasks)".to_string()
    })?;
    let store = TaskStore::init(
        &opened,
        &ctx.env,
        prefix,
        args.value("--default-target-branch"),
        &ctx.sig_env,
        true,
    )?;
    let _ = writeln!(
        ctx.stdout,
        "Initialized tasks ({}) at {}",
        store.config.prefix,
        store.worktree_path.display()
    );
    Ok(())
}

fn cmd_list(
    args: &ParsedArgs,
    ctx: &mut CliContext<'_>,
    title_filter: Option<&str>,
) -> Result<(), String> {
    if title_filter.is_none() && args.value("--status").is_some() && !args.positional.is_empty() {
        return Err("positional status and --status are mutually exclusive".to_string());
    }

    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let include_archived = args.flag("--include-archived");
    let verbose = args.flag("--verbose");

    let status_arg = args.value("--status").or_else(|| {
        if title_filter.is_none() {
            args.positional.first().map(String::as_str)
        } else {
            None
        }
    });

    if let Some(s) = status_arg {
        if s != "all" && !valid_status(s) {
            return Err(format!("invalid status {s:?}"));
        }
    }

    let query_expr = match args.value("--query") {
        Some(q) => Some(parse_query(q, now_unix_secs(), valid_status)?),
        None => None,
    };

    let mut tasks = store.scan(include_archived, false)?;
    let pattern_lower = title_filter.map(|p| p.to_lowercase());
    let state_dir = repo_state_dir(&opened.common_dir);
    let rel_base = opened.work_dir.as_deref().unwrap_or(ctx.cwd.as_path());

    let mut has_active = false;
    let mut has_blocked = false;
    let mut filtered = Vec::new();
    for mut t in tasks.drain(..) {
        if let Some(ref pat) = pattern_lower {
            if !t.title.to_lowercase().contains(pat) {
                continue;
            }
        }
        let described = describe_task_activity(&state_dir, &t, verbose)?;
        let effective_status = described.status;
        has_active = has_active || effective_status == "active";
        has_blocked = has_blocked || effective_status == "blocked";
        let status_ok = match status_arg {
            None => {
                if title_filter.is_some() {
                    true
                } else {
                    matches!(effective_status.as_str(), "open" | "active" | "blocked")
                }
            }
            Some("all") => true,
            Some(exact) => effective_status == exact,
        };
        if !status_ok {
            continue;
        }
        if let Some(ref expr) = query_expr {
            let rec = QueryRecord {
                status: &t.status,
                title: &t.title,
                updated_unix_secs: 0,
            };
            let matched = expr.evaluate(&rec, || store.task_updated_unix(&t))?;
            if !matched {
                continue;
            }
        }
        t.status = effective_status;
        if verbose {
            if let Some(rec) = described.record {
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
            } else if let Some((_, wt_path)) = find_task_worktree(&opened, &ctx.env, &t.id())? {
                let wt = path_relative_to(&wt_path, rel_base).display().to_string();
                t.activity.push(Activity {
                    worktree: wt,
                    session_id: None,
                    session: String::new(),
                });
            }
        }
        filtered.push(t);
    }

    if args.flag("--json") {
        let json = serde_json::to_string_pretty(&filtered).map_err(|e| e.to_string())?;
        let _ = writeln!(ctx.stdout, "{json}");
        return Ok(());
    }

    let p = ctx.stdout_presentation();
    print_task_listing(p, ctx.stdout, &store, &ctx.env, &filtered, None)?;

    if filtered.is_empty() {
        if query_expr.is_some() || title_filter.is_some() {
            let _ = writeln!(ctx.stderr, "No tasks match the specified filters.");
        } else if status_arg.is_none() || status_arg == Some("open") {
            if has_active || has_blocked {
                let _ = writeln!(ctx.stderr, "There are no available open tasks.");
                if has_active {
                    let _ = writeln!(
                        ctx.stderr,
                        "Run `tasks list active --verbose` to see active work."
                    );
                }
                if has_blocked {
                    let _ = writeln!(
                        ctx.stderr,
                        "Run `tasks list blocked` to see tasks waiting for a decision or other input."
                    );
                }
            } else {
                let _ = writeln!(
                    ctx.stderr,
                    "There are no uncompleted tasks.\nRun `tasks list done` or `tasks list merged` to see completed tasks."
                );
            }
        }
    }
    Ok(())
}

fn find_executable_in_path(name: &str, path_env: Option<&OsStr>, cwd: &Path) -> Option<PathBuf> {
    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = if dir.is_absolute() {
            dir.join(name)
        } else {
            cwd.join(dir).join(name)
        };
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return Some(candidate);
            }
        }
    }
    None
}

fn render_markdown(content: &str, raw: bool, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    if raw || !ctx.stdout_is_tty {
        let _ = write!(ctx.stdout, "{content}");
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
                        let _ = writeln!(
                            ctx.stderr,
                            "tasks: glow failed ({}); showing raw Markdown",
                            terminal::plain(&detail)
                        );
                    }
                    Err(e) => {
                        let _ = writeln!(
                            ctx.stderr,
                            "tasks: glow failed ({}); showing raw Markdown",
                            terminal::plain(&e.to_string())
                        );
                    }
                }
            }
            Err(e) => {
                let _ = writeln!(
                    ctx.stderr,
                    "tasks: glow failed ({}); showing raw Markdown",
                    terminal::plain(&e.to_string())
                );
            }
        }
    }

    let _ = write!(ctx.stdout, "{sanitized}");
    Ok(())
}

fn cmd_show(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let task = if let Some(raw) = args.positional.first() {
        let n = parse_task_arg(raw, &store.config.prefix)?;
        store.read(n)?
    } else {
        let tasks = store.scan(false, true)?;
        tasks
            .into_iter()
            .last()
            .ok_or_else(|| "no active tasks found".to_string())?
    };

    render_markdown(&task.content, args.flag("--raw"), ctx)
}

fn cmd_check(ctx: &mut CliContext<'_>) -> Result<(), String> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let count = store.check_all_tasks()?;
    let _ = writeln!(ctx.stdout, "Checked {count} task(s): OK");
    Ok(())
}

fn cmd_create(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), String> {
    let title = args.positional[0].trim();
    if !valid_title(title) {
        return Err(
            "title must be nonempty, single-line text without backslashes or U+2215 (∕)"
                .to_string(),
        );
    }
    if let Some(topic) = args.value("--topic") {
        if !valid_topic(topic) {
            return Err(format!("invalid topic branch name {topic:?}"));
        }
    }

    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let body = match read_body_input(args, ctx.stdin.as_deref_mut())? {
        Some(b) => b,
        None => {
            if ctx.stdout_is_tty {
                let (edited, draft) = edit_in_editor("", "create")?;
                remove_editor_draft(&draft);
                if edited.trim().is_empty() {
                    return Err("cancelled: empty task description".to_string());
                }
                edited
            } else {
                "None provided.".to_string()
            }
        }
    };

    let n = store.next_task_number()?;
    let id = format_id(&store.config.prefix, n);
    let filename = task_filename(&id, title);
    let content = format_new_task(
        &id,
        title,
        args.value("--topic"),
        &store.config.default_target_branch,
        &body,
    );
    let _ = parse_task_record(&content, &id, &filename)?;

    store.commit_changes(
        &[(&filename, content.as_bytes())],
        &[],
        &format!("chore: create {id}"),
        &ctx.sig_env,
    )?;

    let full_path = store.worktree_path.join(&filename);
    ctx.stdout_presentation().write_task_result(
        ctx.stdout,
        "Created",
        &id,
        title,
        &full_path.display().to_string(),
    );
    Ok(())
}

fn cmd_note(args: &ParsedArgs, ctx: &mut CliContext<'_>, is_close: bool) -> Result<(), String> {
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let n = parse_task_arg(&args.positional[0], &store.config.prefix)?;
    let task_lock_path = repo_state_dir(&opened.common_dir).join(format!("task-{n}.lock"));
    let _task_lock = crate::state::StateLock::try_exclusive(&task_lock_path)
        .map_err(|e| format!("task {n} is locked: {e}"))?;
    let task = store.read(n)?;
    let id = task.id();

    let note = match read_body_input(args, ctx.stdin.as_deref_mut())? {
        Some(b) => b,
        None => {
            if ctx.stdout_is_tty {
                let (edited, draft) =
                    edit_in_editor("", if is_close { "close" } else { "comment" })?;
                remove_editor_draft(&draft);
                if edited.trim().is_empty() && !is_close {
                    return Err("cancelled: empty comment".to_string());
                }
                edited
            } else {
                String::new()
            }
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
        store.commit_changes(
            &[(&rel, content.as_bytes())],
            &[],
            &format!("chore: {action} {id}"),
            &ctx.sig_env,
        )?;
    }

    let verb = if is_close { "Closed" } else { "Commented on" };
    ctx.stdout_presentation()
        .write_task_result(ctx.stdout, verb, &id, &task.title, &task.path);
    Ok(())
}

fn cmd_edit(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), String> {
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let n = parse_task_arg(&args.positional[0], &store.config.prefix)?;
    let task_lock_path = repo_state_dir(&opened.common_dir).join(format!("task-{n}.lock"));
    let _task_lock = crate::state::StateLock::try_exclusive(&task_lock_path)
        .map_err(|e| format!("task {n} is locked: {e}"))?;
    let task = store.read(n)?;
    let id = task.id();
    let old_rel = store.relative_path(&task);

    let title_opt = args.value("--title").map(str::trim);
    let body_opt = read_body_input(args, ctx.stdin.as_deref_mut())?;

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
        if !ctx.stdout_is_tty {
            return Err(
                "interactive edit requires a terminal; pass --title, --body, or --body-file"
                    .to_string(),
            );
        }
        let (edited, draft) = edit_in_editor(&task.content, &id.to_ascii_lowercase())?;
        if edited == task.content {
            remove_editor_draft(&draft);
            ctx.stdout_presentation().write_task_result(
                ctx.stdout,
                "Unchanged",
                &id,
                &task.title,
                &task.path,
            );
            return Ok(());
        }
        let parsed_title = parse_title_header(&edited, &id)
            .map_err(|e| format!("{e}; draft preserved at {}", draft.display()))?;
        let new_base = task_filename(&id, &parsed_title);
        if let Err(e) = parse_task_record(&edited, &id, &new_base) {
            return Err(format!("{e}; draft preserved at {}", draft.display()));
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
        ctx.stdout_presentation().write_task_result(
            ctx.stdout,
            "Unchanged",
            &id,
            &task.title,
            &task.path,
        );
        return Ok(());
    }
    let deletes: Vec<&str> = if new_rel != old_rel {
        vec![old_rel.as_str()]
    } else {
        Vec::new()
    };

    store.commit_changes(
        &[(&new_rel, new_content.as_bytes())],
        &deletes,
        &format!("chore: edit {id}"),
        &ctx.sig_env,
    )?;

    let new_path = store.worktree_path.join(&new_rel);
    ctx.stdout_presentation().write_task_result(
        ctx.stdout,
        "Edited",
        &id,
        &new_title,
        &new_path.display().to_string(),
    );
    Ok(())
}

fn acquire_task_locks(state_dir: &Path, numbers: &[usize]) -> Result<Vec<StateLock>, String> {
    let mut sorted: Vec<usize> = numbers.to_vec();
    sorted.sort_unstable();
    let mut locks = Vec::with_capacity(sorted.len());
    for n in sorted {
        let path = state_dir.join(format!("task-{n}.lock"));
        let lock =
            StateLock::try_exclusive(&path).map_err(|e| format!("task {n} is locked: {e}"))?;
        locks.push(lock);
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

fn cmd_archive(args: &ParsedArgs, ctx: &mut CliContext<'_>, archive: bool) -> Result<(), String> {
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let state_dir = repo_state_dir(&opened.common_dir);

    if archive && args.value("--query").is_some() {
        if !args.positional.is_empty() {
            return Err("cannot pass both task numbers and --query to archive".to_string());
        }
        let q = args.value("--query").unwrap();
        let expr = parse_query(q, now_unix_secs(), valid_status)?;
        let tasks = store.scan(false, false)?;
        let mut selected = Vec::new();
        for t in tasks {
            let rec = QueryRecord {
                status: &t.status,
                title: &t.title,
                updated_unix_secs: 0,
            };
            if expr.evaluate(&rec, || store.task_updated_unix(&t))? {
                selected.push(t);
            }
        }
        if selected.is_empty() {
            let _ = writeln!(ctx.stdout, "No unarchived tasks match the query.");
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
            let _ = writeln!(
                ctx.stdout,
                "No changes made; confirmation requires a terminal."
            );
            return Ok(());
        }
        let _ = write!(ctx.stdout, "Archive these tasks? Type yes to confirm: ");
        let _ = ctx.stdout.flush();
        let reply = read_confirmation_line(ctx.stdin.as_deref_mut())?;
        if reply.as_deref().map(str::trim) != Some("yes") {
            let _ = writeln!(ctx.stdout, "Archive cancelled; no changes made.");
            return Ok(());
        }
        let nums: Vec<usize> = selected.iter().map(|t| t.number).collect();
        let _locks = acquire_task_locks(&state_dir, &nums)?;
        let moved = store.move_tasks(&nums, true, &ctx.sig_env)?;
        let _ = writeln!(ctx.stdout, "Archived {} task(s).", moved.len());
        return Ok(());
    }

    if args.positional.is_empty() {
        return Err(format!(
            "usage: tasks {} NUMBER [NUMBER ...]",
            if archive { "archive" } else { "unarchive" }
        ));
    }

    let mut nums = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in &args.positional {
        let n = parse_task_arg(raw, &store.config.prefix)?;
        if !seen.insert(n) {
            return Err(format!(
                "duplicate task number: {}",
                format_id(&store.config.prefix, n)
            ));
        }
        nums.push(n);
    }
    let _locks = if archive {
        Some(acquire_task_locks(&state_dir, &nums)?)
    } else {
        None
    };
    let moved = store.move_tasks(&nums, archive, &ctx.sig_env)?;
    let verb = if archive { "Archived" } else { "Unarchived" };
    let p = ctx.stdout_presentation();
    for t in &moved {
        p.write_task_result(ctx.stdout, verb, &t.id(), &t.title, &t.path);
    }
    Ok(())
}

fn cmd_store(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), String> {
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let n = parse_task_arg(&args.positional[0], &store.config.prefix)?;
    let task = store.read(n)?;

    if args.positional.len() == 1 {
        for name in store.artifacts(&task)? {
            let full = store
                .worktree_path
                .join(task.artifact_directory())
                .join(&name);
            let rel = path_relative_to(&full, &ctx.cwd);
            let _ = writeln!(ctx.stdout, "{}", ctx.sanitize(&rel.display().to_string()));
        }
        return Ok(());
    }

    let mut files = Vec::new();
    for raw_path in &args.positional[1..] {
        let p = Path::new(raw_path);
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| format!("invalid artifact path {raw_path:?}"))?
            .to_owned();
        let (bytes, _) = read_bounded_regular_file(p, false, 16 << 20)
            .map_err(|e| format!("read artifact {raw_path:?}: {e}"))?;
        files.push((name, bytes));
    }

    let stored = store.store_artifacts(&task, &files, &ctx.sig_env)?;
    for rel in stored {
        let full = store.worktree_path.join(&rel);
        let disp = path_relative_to(&full, &ctx.cwd);
        let _ = writeln!(ctx.stdout, "{}", disp.display());
    }
    Ok(())
}

fn cmd_worktree(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), String> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let n = parse_task_arg(&args.positional[0], &store.config.prefix)?;
    let id = format_id(&store.config.prefix, n);
    if let Some((_, wt_path)) = find_task_worktree(&opened, &ctx.env, &id)? {
        let rel = path_relative_to(&wt_path, &ctx.cwd);
        let _ = writeln!(ctx.stdout, "{}", rel.display());
    }
    Ok(())
}

fn cmd_sh(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    if args.passthrough.is_empty() {
        return Err(CommandError::Message(
            "usage: tasks sh [--worktree PATH] NUMBER [--] COMMAND [ARG ...]".to_string(),
        ));
    }
    if args.passthrough[0].is_empty() {
        return Err(CommandError::Message(
            "command must not be empty".to_string(),
        ));
    }
    if let Some(custom) = args.value("--worktree") {
        if custom.is_empty() {
            return Err(CommandError::Message(
                "--worktree requires a nonempty path".to_string(),
            ));
        }
    }
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let n = parse_task_arg(&args.positional[0], &store.config.prefix)?;
    let task = store.read(n)?;
    let id = task.id();

    let lease_path = checkout_use_lock_path(&repo_state_dir(&opened.common_dir), &id);
    let _checkout_lease = StateLock::try_shared(&lease_path).map_err(|e| match e {
        LockError::Busy => {
            CommandError::Message(format!("checkout cleanup in progress for {id}; retry"))
        }
        other => CommandError::Message(other.to_string()),
    })?;

    let wt_path = if let Some(custom) = args.value("--worktree") {
        let p = PathBuf::from(custom);
        if p.is_absolute() { p } else { ctx.cwd.join(p) }
    } else {
        find_task_worktree(&opened, &ctx.env, &id)?
            .map(|(_, p)| p)
            .ok_or_else(|| format!("no existing checkout found for {id}"))?
    };

    match run_interactive_detailed(&args.passthrough, Some(&wt_path), &[]) {
        InteractiveOutcome::Exited(0) => Ok(()),
        InteractiveOutcome::Exited(code) => Err(CommandError::Exit {
            code,
            message: format!("{:?} exited with status {code}", args.passthrough[0]),
        }),
        InteractiveOutcome::Signaled(sig) => Err(CommandError::Exit {
            code: 128 + sig,
            message: format!("{:?}: terminated by signal {sig}", args.passthrough[0]),
        }),
        InteractiveOutcome::SpawnError { code, message } => {
            Err(CommandError::Exit { code, message })
        }
    }
}

fn cmd_status(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), String> {
    if args.flag("--json") && args.flag("--watch") {
        return Err("cannot combine --json and --watch".to_string());
    }
    if args.flag("--watch") {
        if !ctx.stdin_is_tty || !ctx.stdout_is_tty || ctx.term.as_deref() == Some("dumb") {
            return Err("tasks status --watch requires an interactive terminal".to_string());
        }
        let user_cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
        let terminal_status = resolve_terminal_status(&user_cfg, ctx)?;
        let mut prog_status = make_program_status(terminal_status, ctx);
        return watch_status_loop_with_status(
            &ctx.cwd,
            &ctx.env,
            ctx.stdout,
            std::time::Duration::from_millis(500),
            None,
            Some((&mut prog_status, ctx.stderr)),
        );
    }
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let report = build_status_report(&opened, &ctx.env, &store)?;
    if args.flag("--json") {
        let json = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
        let _ = writeln!(ctx.stdout, "{json}");
        return Ok(());
    }
    if report.merging {
        let _ = writeln!(ctx.stdout, "Merge in progress.");
    }
    if report.tasks.is_empty() {
        let _ = writeln!(ctx.stdout, "No active or blocked tasks.");
        return Ok(());
    }
    for t in &report.tasks {
        let status_disp = match t.pid {
            Some(pid) => format!("{} (pid {pid})", t.status),
            None => t.status.clone(),
        };
        let mut line = format!("{}\t{}\t{}", t.id, status_disp, ctx.sanitize(&t.title));
        if let Some(ref wt) = t.worktree {
            let abbr = abbreviate_home(Path::new(wt), ctx.env.home.as_deref());
            line.push_str(&format!("\t{}", ctx.sanitize(&abbr)));
        }
        if let Some(ref sess) = t.session {
            let abbr = abbreviate_home(Path::new(sess), ctx.env.home.as_deref());
            line.push_str(&format!("\t{}", ctx.sanitize(&abbr)));
        }
        if let Some(ref act) = t.activity {
            line.push_str(&format!("\t{}", ctx.sanitize(act)));
        }
        if let Some(ref reason) = t.reason {
            line.push_str(&format!("\t{}", ctx.sanitize(reason)));
        }
        let _ = writeln!(ctx.stdout, "{line}");
    }
    Ok(())
}

fn cmd_tail(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), String> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let n = if let Some(raw) = args.positional.first() {
        parse_task_arg(raw, &store.config.prefix)?
    } else {
        let active: Vec<Task> = store
            .scan(false, false)?
            .into_iter()
            .filter(|t| t.status == "active")
            .collect();
        if active.len() != 1 {
            return Err("pass NUMBER to tail (no single active task found)".to_string());
        }
        active[0].number
    };
    let id = format_id(&store.config.prefix, n);
    let state_dir = repo_state_dir(&opened.common_dir);
    let saved = workflow::read_task_session(&state_dir, n)?;
    let (session_path, expected_id, wt_path) = if let Some(rec) = saved {
        (
            PathBuf::from(rec.session_file),
            rec.session_id,
            PathBuf::from(rec.worktree),
        )
    } else {
        (
            state_dir
                .join("sessions")
                .join(format!("{}.jsonl", id.to_ascii_lowercase())),
            None,
            find_task_worktree(&opened, &ctx.env, &id)?
                .map(|(_, p)| p)
                .unwrap_or_else(|| workflow::default_task_worktree_dir(&opened, &id)),
        )
    };
    let follow = !args.flag("--no-follow");
    tail_session_file(
        &session_path,
        &wt_path,
        expected_id.as_deref(),
        ctx.stdout,
        ctx.stdout_is_tty,
        follow,
        None,
    )
}

fn cmd_merge(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let n = if let Some(raw) = args.positional.first() {
        parse_task_arg(raw, &store.config.prefix)?
    } else {
        let head = read_head(&opened)?;
        head.branch
            .as_deref()
            .and_then(|b| task_branch_number(&store.config.prefix, b))
            .ok_or_else(|| "pass NUMBER when not on a task branch".to_string())?
    };
    let custom_wt = args.value("--worktree").map(Path::new);
    let out_pres = ctx.stdout_presentation();
    let err_pres = ctx.stderr_presentation();
    merge_task_with_presentation(
        &opened,
        &ctx.env,
        &mut store,
        n,
        custom_wt,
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
    let custom_wt = args.value("--worktree").map(Path::new);
    if parallel && custom_wt.is_some() {
        return Err(CommandError::Message(
            "cannot combine --parallel with --worktree".to_string(),
        ));
    }
    let user_cfg = load_user_config(ctx.xdg_config_home.as_deref(), ctx.env.home.as_deref())?;
    let terminal_status = resolve_terminal_status(&user_cfg, ctx)?;
    let opened = open_repo(ctx)?;
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let no_merge = args.flag("--no-merge");
    let mut numbers = Vec::with_capacity(args.positional.len());
    for raw in &args.positional {
        numbers.push(parse_task_arg(raw, &store.config.prefix)?);
    }
    if !interactive && background {
        let pid = launch_background_run(
            &ctx.cwd,
            &numbers,
            args.value("--model"),
            args.value("--prompt"),
            no_merge,
            parallel,
        )?;
        let _ = writeln!(ctx.stdout, "Started background run (pid {pid})");
        return Ok(());
    }
    let out_pres = ctx.stdout_presentation();
    let err_pres = ctx.stderr_presentation();
    let mut prog_status = make_program_status(!interactive && terminal_status, ctx);
    if !interactive {
        prog_status.working(ctx.stderr);
    }
    let res: Result<(), CommandError> = if !interactive && parallel && numbers.len() > 1 {
        launch_parallel_runs(
            &ctx.cwd,
            &ctx.env,
            &user_cfg,
            &numbers,
            args.value("--model"),
            args.value("--prompt"),
            no_merge,
            &ctx.sig_env,
            ctx.stdout,
        )
        .map_err(CommandError::Message)
    } else {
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
                custom_wt,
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
        run_res
    };
    if !interactive {
        prog_status.finish(ctx.stderr, res.is_ok(), false);
    }
    res
}

fn reject_go_task_reference(title: &str) -> Result<(), String> {
    let digits = match title.split_once('-') {
        Some((prefix, rest)) => {
            let pb = prefix.as_bytes();
            if pb.is_empty()
                || !pb[0].is_ascii_alphabetic()
                || !pb.iter().all(|b| b.is_ascii_alphanumeric())
            {
                return Ok(());
            }
            rest
        }
        None => title,
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(());
    }
    match digits.parse::<usize>() {
        Ok(n) if n > 0 => Err(format!(
            "`tasks go` expects a title, not a task reference; use `tasks run {n}` instead"
        )),
        _ => Err(
            "`tasks go` expects a title, not a task reference; use `tasks run NUMBER` with a valid positive task number"
                .to_string(),
        ),
    }
}

fn cmd_go(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let title = args.positional[0].trim();
    if !valid_title(title) {
        return Err(CommandError::Message(
            "title must be nonempty, single-line text without backslashes or U+2215 (∕)"
                .to_string(),
        ));
    }
    reject_go_task_reference(title)?;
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
    let mut store = TaskStore::open(&opened, &ctx.env)?;
    let n = store.next_task_number()?;
    let id = format_id(&store.config.prefix, n);
    let filename = task_filename(&id, title);
    let content = format_new_task(
        &id,
        title,
        args.value("--topic"),
        &store.config.default_target_branch,
        "None provided.",
    );
    let _ = parse_task_record(&content, &id, &filename)?;
    store.commit_changes(
        &[(&filename, content.as_bytes())],
        &[],
        &format!("chore: create {id}"),
        &ctx.sig_env,
    )?;
    if args.flag("--background") {
        let pid = launch_background_run(
            &ctx.cwd,
            &[n],
            args.value("--model"),
            args.value("--prompt"),
            false,
            false,
        )?;
        let _ = writeln!(
            ctx.stdout,
            "Created {id} and started background run (pid {pid})"
        );
        return Ok(());
    }
    let out_pres = ctx.stdout_presentation();
    let err_pres = ctx.stderr_presentation();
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

fn cmd_cleanup(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), String> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let filter = match args.positional.first() {
        Some(raw) => Some(parse_task_arg(raw, &store.config.prefix)?),
        None => None,
    };
    let candidates = find_cleanup_candidates(&opened, &ctx.env, &store, filter)?;
    if args.flag("--apply") {
        return apply_cleanup(
            &ctx.cwd,
            &opened,
            &ctx.env,
            &candidates,
            &ctx.sig_env,
            ctx.stdout,
        );
    }
    for c in &candidates {
        if let Some((_, ref wt)) = c.worktree {
            let _ = writeln!(ctx.stdout, "{}\t{}\t{}", c.id, c.branch, wt.display());
        } else {
            let _ = writeln!(ctx.stdout, "{}\t{}", c.id, c.branch);
        }
    }
    if !candidates.is_empty() {
        let _ = writeln!(ctx.stderr, "Run `tasks cleanup --apply` to remove these.");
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
