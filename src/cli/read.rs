use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

use crate::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use crate::inspect::{STATUS_IGNORED, STATUS_WT_NEW, status_and_index_audit};
use crate::process::{InteractiveOutcome, run_piped_stdin_interactive, signal_name};
use crate::query::{QueryExpr, QueryRecord};
use crate::state::repo_state_dir;
use crate::store::{Activity, Task, TaskHistory, TaskStore, valid_status};
use crate::terminal::{self, Presentation};

use super::args::{ParsedArgs, format_general_help};
use super::workflow::{
    ActivityState, PathFormatter, TaskSessionRecord, describe_task_activity_in_state,
    find_executable_in_path,
};
use super::{CliContext, CommandError, io_err, open_repo, path_relative_to, resolve_task_numbers};

const NEEDS_UPDATED_SENTINEL: &str = "\0__TASKS_NEEDS_UPDATED__";

pub(super) struct QueryMatcher<'a> {
    expr: Option<&'a QueryExpr>,
    store: &'a TaskStore<'a>,
    history: Option<TaskHistory<'a>>,
}

impl<'a> QueryMatcher<'a> {
    pub(super) fn new(expr: Option<&'a QueryExpr>, store: &'a TaskStore<'a>) -> Self {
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

    pub(super) fn prefetch(&mut self, tasks: &[Task]) -> Result<(), String> {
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

    pub(super) fn matches_with_updated(
        &mut self,
        task: &Task,
    ) -> Result<(bool, Option<i64>), String> {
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

pub(super) fn print_task_listing(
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
            record: Option<TaskSessionRecord>,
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

pub(super) fn cmd_bare_recent(ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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

pub(super) fn cmd_list(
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

pub(super) fn cmd_show(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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

pub(super) fn cmd_check(ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let count = store.check_all_tasks()?;
    writeln!(ctx.stdout, "Checked {count} task(s): OK").map_err(io_err)?;
    Ok(())
}
