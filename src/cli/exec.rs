use std::path::{Path, PathBuf};

use crate::config::load_user_config;
use crate::inspect::read_head;
use crate::process::{InteractiveOutcome, run_interactive_detailed_with_files, signal_name};
use crate::state::{LockError, StateLock, repo_state_dir};
use crate::store::{BRANCH, Task, TaskStore, valid_title, valid_topic, validate_destination_name};
use crate::tail::{open_validated_tail_session, tail_session_file};
use crate::terminal::{self, ProgramStatus};
use crate::transactions::branch_signatures;

use super::args::ParsedArgs;
use super::workflow::{
    self, ActivityState, DetachedReadyReporter, IoPresentation, LaunchEnv, LaunchOptions,
    PARALLEL_TERMINATE_GRACE, ParallelError, ParallelRunOptions, PathFormatter, PiSessionDirs,
    StopOptions, WatchError, build_status_report_with_errors, checkout_use_lock_path,
    describe_task_activity_in_state, find_checkout, find_executable_in_path,
    launch_detached_background, launch_parallel_runs_with_stdout_status, launch_pi_with_status,
    merge_task_with_presentation_and_cwd, render_status_report, run_cleanup, run_detached_command,
    stop_tasks, task_branch_number, watch_status_interactive,
};
use super::{
    CliContext, CommandError, io_err, make_program_status, open_repo, path_relative_to,
    require_worktree_or_project_root, resolve_task_numbers, resolve_terminal_status,
};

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

pub(super) fn cmd_worktree(
    args: &ParsedArgs,
    ctx: &mut CliContext<'_>,
) -> Result<(), CommandError> {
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

pub(super) fn cmd_sh(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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

pub(super) fn cmd_status(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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

pub(super) fn cmd_tail(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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

pub(super) fn cmd_merge(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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

pub(super) fn cmd_pi_or_run(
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
    let launch_env = LaunchEnv {
        cwd: &ctx.cwd,
        env: &ctx.env,
        sig_env: &ctx.sig_env,
    };
    let launch_opts = LaunchOptions {
        interactive,
        model: args.value("--model"),
        prompt: args.value("--prompt"),
        worktree: custom_wt.as_deref(),
        no_merge,
        pi_dirs,
    };
    if !interactive && background {
        launch_detached_background(
            &store,
            &numbers,
            launch_env,
            &launch_opts,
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
            &mut store,
            &user_cfg,
            n,
            launch_env,
            &launch_opts,
            IoPresentation {
                out: ctx.stdout,
                err: ctx.stderr,
                out_pres,
                err_pres,
                prog_status: status_opt,
            },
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

pub(super) fn cmd_go(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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
    let launch_env = LaunchEnv {
        cwd: &ctx.cwd,
        env: &ctx.env,
        sig_env: &ctx.sig_env,
    };
    let launch_opts = LaunchOptions {
        model: args.value("--model"),
        prompt: args.value("--prompt"),
        pi_dirs,
        ..LaunchOptions::default()
    };
    if args.flag("--background") {
        launch_detached_background(
            &store,
            &[n],
            launch_env,
            &launch_opts,
            false,
            ctx.stdout,
            out_pres,
        )?;
        return Ok(());
    }
    let mut prog_status = make_program_status(terminal_status, ctx);
    let res = launch_pi_with_status(
        &mut store,
        &user_cfg,
        n,
        launch_env,
        &launch_opts,
        IoPresentation {
            out: ctx.stdout,
            err: ctx.stderr,
            out_pres,
            err_pres,
            prog_status: Some(&mut prog_status),
        },
    )
    .map_err(CommandError::from);
    prog_status.finish(
        ctx.stdout,
        res.is_ok(),
        matches!(res, Err(CommandError::Interrupted(_))),
    );
    res
}

pub(super) fn cmd_run_detached(
    args: &ParsedArgs,
    ctx: &mut CliContext<'_>,
) -> Result<(), CommandError> {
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
    let launch_env = LaunchEnv {
        cwd: &ctx.cwd,
        env: &ctx.env,
        sig_env: &ctx.sig_env,
    };
    let launch_opts = LaunchOptions {
        model: args.value("--model"),
        prompt: args.value("--prompt"),
        worktree: custom_wt.as_deref(),
        no_merge: args.flag("--no-merge"),
        pi_dirs: PiSessionDirs {
            agent_dir: ctx.pi_coding_agent_dir.as_deref(),
            session_dir: ctx.pi_coding_agent_session_dir.as_deref(),
        },
        ..LaunchOptions::default()
    };
    run_detached_command(
        &mut store,
        &user_cfg,
        reporter,
        &numbers,
        launch_env,
        &launch_opts,
    )
    .map_err(CommandError::from)
}

pub(super) fn cmd_stop(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
    let opened = open_repo(ctx)?;
    require_worktree_or_project_root(&opened)?;
    let store = TaskStore::open(&opened, &ctx.env)?;
    let numbers = resolve_task_numbers(args, &store.config.prefix)?;
    let out_pres = ctx.stdout_presentation();
    stop_tasks(
        &opened,
        &ctx.env,
        &store,
        &ctx.cwd,
        &numbers,
        StopOptions {
            no_wait: args.flag("--no-wait"),
            ..StopOptions::default()
        },
        ctx.stdout,
        out_pres,
    )?;
    Ok(())
}

pub(super) fn cmd_cleanup(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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
