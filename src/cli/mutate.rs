use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::discovery::has_colocated_jj;
use crate::query::format_utc_rfc3339;
use crate::safe_fs::{SafeFsError, read_bounded_stream, read_regular_file};
use crate::state::{StateLock, repo_state_dir};
use crate::store::{
    BRANCH, RepoConfig, Task, TaskStore, append_note, format_id, parse_status, parse_title_header,
    parse_topic, task_filename, valid_title, valid_topic, validate_destination_name,
    with_description, with_status, with_title,
};
use crate::tail::now_unix_secs;
use crate::terminal;
use crate::transactions::branch_signatures;

use super::args::ParsedArgs;
use super::read::{QueryMatcher, print_task_listing};
use super::workflow::{
    ActivityState, EditorDraft, EditorRunError, PathFormatter, acquire_task_lock,
    check_task_unlocked, create_editor_draft, describe_task_activity_in_state,
    resolve_editor_command, run_editor_command,
};
use super::{
    CliContext, CommandError, io_err, open_repo, path_relative_to,
    require_worktree_or_project_root, resolve_task_numbers,
};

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

pub(super) fn cmd_init(ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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

pub(super) fn cmd_create(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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

pub(super) fn cmd_note(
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

pub(super) fn cmd_edit(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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

pub(super) fn cmd_archive(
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

pub(super) fn cmd_store(args: &ParsedArgs, ctx: &mut CliContext<'_>) -> Result<(), CommandError> {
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
