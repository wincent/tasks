use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::config::UserConfig;
use crate::discovery::{
    DiscoveryEnv, OpenHooks, OpenedRepository, has_colocated_jj, open_fail_closed,
};
use crate::inspect::read_head;
use crate::process::{
    GroupPipedOutcome, InteractiveOutcome, run_group_piped_stdout,
    run_interactive_detailed_with_files, signal_name,
};
use crate::state::{StateLock, ensure_state_dir, repo_state_dir};
use crate::store::{
    BRANCH as STORE_BRANCH, Task, TaskStore, has_merge_conflict, metadata_lock_path,
    resolve_task_destination,
};
use crate::terminal::{Presentation, ProgramStatus};
use crate::transactions::{SignatureEnv, branch_signatures};

use super::WorkflowError;
use super::detached::{DetachedLaunch, DetachedRuntime};
use super::hooks::{resolve_hooks_dir, run_hook_if_present_streaming};
use super::merge::{
    merge_task_locked, require_clean_worktree, resolve_destination_tip, short_result,
};
use super::parallel::{find_executable_in_path, run_log_path};
use super::paths::PathFormatter;
use super::sessions::{
    PiSessionDirs, TaskSessionRecord, acquire_task_lock, prepare_pi_session, read_task_session,
    run_lock_path, write_task_session,
};
use super::worktrees::{
    ensure_task_worktree, find_checkout, is_ancestor, resolve_canonical_path, task_branch_name,
};

fn launch_prompt(task: &Task, interactive: bool, hint: Option<&str>, colocated_jj: bool) -> String {
    let id = task.id();
    let mut prompt = if interactive {
        format!(
            "Read {id} at {:?}. Work only in this checkout on the current task branch, and do not edit the task file directly. Ask if anything is unclear or needs a decision; otherwise implement the task, run proportionate checks, and commit your changes before exiting. Do not merge; `tasks` handles task status and merging.",
            task.path
        )
    } else {
        format!(
            "Read {id} at {:?}. Work only in this checkout on the current task branch, and do not edit the task file directly. Implement the task, run proportionate checks, commit your changes, and summarize what changed and which checks ran. If no changes are needed, explain why. If you cannot finish, start your final response with 'Needs attention:' and explain what remains. Do not merge; `tasks` handles task status and merging.",
            task.path
        )
    };
    if colocated_jj {
        prompt.push_str(
            " This checkout is a Git linked worktree, not a Jujutsu workspace. Use `git` -- never `jj` -- for status, diffs, and commits here, because `jj` walks up ancestor directories into the parent repository's `.jj/` and ignores this worktree.",
        );
    }
    if let Some(h) = hint {
        if !h.is_empty() {
            prompt.push_str("\n\nAdditional instructions for this run:\n");
            prompt.push_str(h);
        }
    }
    prompt
}

const ATTENTION_LABEL: &str = "Needs attention:";
const PI_PROGRESS_MAX_LINE: usize = 1024 * 1024;
const PI_PROGRESS_RETAIN_CAP: usize = 64 * 1024;

fn needs_attention(summary: &str) -> bool {
    summary
        .get(..ATTENTION_LABEL.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(ATTENTION_LABEL))
}

#[derive(Default)]
struct PiJsonProgress {
    summary: String,
    failure: String,
    pending: Vec<u8>,
    skip: bool,
}

impl PiJsonProgress {
    fn push_bytes(&mut self, mut data: &[u8], out: &mut dyn Write, out_pres: Presentation) {
        while !data.is_empty() {
            let (line, rest, end) = match data.iter().position(|&b| b == b'\n') {
                Some(idx) => (&data[..idx], &data[idx + 1..], true),
                None => (data, &[][..], false),
            };
            if self.pending.len() + line.len() > PI_PROGRESS_MAX_LINE {
                self.skip = true;
                self.pending = Vec::new();
            }
            if !self.skip {
                if end && self.pending.is_empty() {
                    self.handle_bytes(line, out, out_pres);
                    data = rest;
                    continue;
                }
                self.pending.extend_from_slice(line);
            }
            if end {
                if !self.skip {
                    let buffered = std::mem::take(&mut self.pending);
                    self.handle_bytes(&buffered, out, out_pres);
                    if buffered.capacity() <= PI_PROGRESS_RETAIN_CAP {
                        let mut reused = buffered;
                        reused.clear();
                        self.pending = reused;
                    }
                } else if self.pending.capacity() > PI_PROGRESS_RETAIN_CAP {
                    self.pending = Vec::new();
                } else {
                    self.pending.clear();
                }
                self.skip = false;
            }
            data = rest;
        }
    }

    fn finish(&mut self, out: &mut dyn Write, out_pres: Presentation) {
        if !self.skip && !self.pending.is_empty() {
            let buffered = std::mem::take(&mut self.pending);
            self.handle_bytes(&buffered, out, out_pres);
        }
        self.pending = Vec::new();
        self.skip = false;
    }

    fn handle_bytes(&mut self, raw: &[u8], out: &mut dyn Write, out_pres: Presentation) {
        let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
        let Ok(line) = std::str::from_utf8(trimmed) else {
            return;
        };
        self.handle_line(line, out, out_pres);
    }

    fn handle_line(&mut self, line: &str, out: &mut dyn Write, out_pres: Presentation) {
        if !line.contains("\"tool_execution_start\"")
            && !line.contains("\"tool_execution_end\"")
            && !line.contains("\"message_end\"")
        {
            return;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        let Some(kind) = val.get("type").and_then(|v| v.as_str()) else {
            return;
        };
        let mut attention = false;
        let msg = match kind {
            "tool_execution_start" => {
                let name = val.get("toolName").and_then(|v| v.as_str()).unwrap_or("");
                Some(format!("Running {}...", crate::terminal::plain(name)))
            }
            "tool_execution_end" => {
                if val
                    .get("isError")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    let name = val.get("toolName").and_then(|v| v.as_str()).unwrap_or("");
                    Some(format!(
                        "{} reported an error (see `tasks tail`).",
                        crate::terminal::plain(name)
                    ))
                } else {
                    None
                }
            }
            "message_end" => {
                let Some(m) = val.get("message").and_then(|v| v.as_object()) else {
                    return;
                };
                if m.get("role").and_then(|v| v.as_str()) != Some("assistant") {
                    return;
                }
                self.failure.clear();
                if let Some(sr) = m.get("stopReason").and_then(|v| v.as_str()) {
                    if matches!(sr, "error" | "aborted" | "length") {
                        let em = m.get("errorMessage").and_then(|v| v.as_str()).unwrap_or("");
                        self.failure = if em.is_empty() {
                            format!("Pi stopped: {sr}")
                        } else {
                            em.to_owned()
                        };
                    }
                }
                let mut parts = Vec::new();
                if let Some(arr) = m.get("content").and_then(|v| v.as_array()) {
                    for item in arr {
                        if item.get("type").and_then(|v| v.as_str()) == Some("text") {
                            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                                parts.push(t);
                            }
                        }
                    }
                }
                let raw_text = parts.join("\n");
                let clean = crate::terminal::plain(raw_text.trim());
                self.summary = clean.clone();
                if clean.is_empty() {
                    None
                } else {
                    attention = needs_attention(&clean);
                    Some(clean)
                }
            }
            _ => None,
        };
        if let Some(mut text) = msg {
            if attention && text.len() >= ATTENTION_LABEL.len() {
                let label = &text[..ATTENTION_LABEL.len()];
                text = format!(
                    "{}{}",
                    out_pres.paint(label, "1;4"),
                    &text[ATTENTION_LABEL.len()..]
                );
            }
            let _ = writeln!(out, "{text}");
            let _ = out.flush();
        }
    }
}

fn safe_run_result_note(note: &str) -> String {
    if !has_merge_conflict(note) {
        return note.to_owned();
    }
    let mut width = 3usize;
    let mut run = 0usize;
    for b in note.bytes() {
        if b == b'`' {
            run += 1;
            if run >= width {
                width = run + 1;
            }
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat(width);
    format!("{fence}text\n{note}\n{fence}")
}

#[allow(clippy::too_many_arguments)]
fn record_launch_blocked(
    store: &mut TaskStore<'_>,
    state_dir: &Path,
    number: usize,
    id: &str,
    wt_path: &Path,
    session: &mut TaskSessionRecord,
    reason: String,
    sig_env: &SignatureEnv,
    paths: &PathFormatter,
) -> WorkflowError {
    record_launch_blocked_with_code(
        store, state_dir, number, id, wt_path, session, 1, reason, sig_env, paths,
    )
}

#[allow(clippy::too_many_arguments)]
fn record_launch_blocked_with_code(
    store: &mut TaskStore<'_>,
    state_dir: &Path,
    number: usize,
    id: &str,
    wt_path: &Path,
    session: &mut TaskSessionRecord,
    code: i32,
    reason: String,
    sig_env: &SignatureEnv,
    paths: &PathFormatter,
) -> WorkflowError {
    session.reason = short_result(&reason);
    let _ = write_task_session(state_dir, number, session);
    let _ = store.commit_status_for_topic(number, "blocked", None, None, sig_env);
    let message = format!(
        "{id} needs attention: {reason}\nCheckout: {}; session: {}\nContinue with `tasks run {number}`",
        paths.format_path(wt_path),
        paths.format(&session.session_file)
    );
    if code == 1 || code == 0 {
        WorkflowError::Message(message)
    } else {
        WorkflowError::Exit { code, message }
    }
}

/// Launch Pi with optional OSC 7501 `ProgramStatus` emitted to `out` only
/// after preflight checks pass.
#[allow(clippy::too_many_arguments)]
pub fn launch_pi_with_status(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    cwd: &Path,
    user_cfg: &UserConfig,
    number: usize,
    interactive: bool,
    model_opt: Option<&str>,
    prompt_opt: Option<&str>,
    custom_worktree: Option<&Path>,
    no_merge: bool,
    sig_env: &SignatureEnv,
    pi_dirs: PiSessionDirs<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    out_pres: Presentation,
    err_pres: Presentation,
    prog_status: Option<&mut ProgramStatus>,
) -> Result<(), WorkflowError> {
    launch_pi_with_detached(
        opened,
        env,
        store,
        cwd,
        user_cfg,
        number,
        interactive,
        model_opt,
        prompt_opt,
        custom_worktree,
        no_merge,
        sig_env,
        pi_dirs,
        out,
        err,
        out_pres,
        err_pres,
        prog_status,
        None,
    )
}

fn revalidate_task_checkout(
    work_dir: &Path,
    expected_git_dir: &Path,
    expected_common_dir: &Path,
    expected_branch: Option<&str>,
    env: &DiscoveryEnv,
    paths: &PathFormatter,
) -> Result<(), String> {
    let wt_open = open_fail_closed(work_dir, env, &OpenHooks::default())?;
    if wt_open.git_dir != expected_git_dir
        || wt_open.common_dir != expected_common_dir
        || wt_open.work_dir.as_deref() != Some(work_dir)
    {
        return Err(format!(
            "task checkout {} changed during launch; retry",
            paths.format_path(work_dir)
        ));
    }
    if let Some(expected) = expected_branch {
        let head = read_head(&wt_open)?;
        if head.branch.as_deref() != Some(expected) {
            return Err(format!(
                "task checkout {} changed during launch; retry",
                paths.format_path(work_dir)
            ));
        }
    }
    resolve_hooks_dir(&wt_open, env)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn launch_pi_with_detached(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    cwd: &Path,
    user_cfg: &UserConfig,
    number: usize,
    interactive: bool,
    model_opt: Option<&str>,
    prompt_opt: Option<&str>,
    custom_worktree: Option<&Path>,
    no_merge: bool,
    sig_env: &SignatureEnv,
    pi_dirs: PiSessionDirs<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    out_pres: Presentation,
    err_pres: Presentation,
    mut prog_status: Option<&mut ProgramStatus>,
    mut detached: Option<&mut DetachedRuntime>,
) -> Result<(), WorkflowError> {
    let _ = branch_signatures(opened, env, STORE_BRANCH, sig_env)?;
    let paths = PathFormatter::for_env(cwd, env);
    let repo_container = opened
        .common_dir
        .parent()
        .unwrap_or(opened.common_dir.as_path());
    let scope = fs::canonicalize(repo_container).unwrap_or_else(|_| repo_container.to_path_buf());

    struct TaskLockGuard {
        lock: StateLock,
        release_on_drop: bool,
    }
    impl Drop for TaskLockGuard {
        fn drop(&mut self) {
            if self.release_on_drop {
                self.lock.release();
            }
        }
    }

    let state_dir = repo_state_dir(&opened.common_dir);
    ensure_state_dir(&state_dir).map_err(WorkflowError::Message)?;
    let mut task_lock = TaskLockGuard {
        lock: acquire_task_lock(&state_dir, &store.config.prefix, number, &paths)
            .map_err(WorkflowError::Message)?,
        release_on_drop: true,
    };

    // Re-open fresh metadata and validate ticket cleanliness under
    // `metadata_lock` (`task_lock` -> `metadata_lock`) so concurrent parallel
    // workers committing to `refs/heads/tasks` and updating `tasks/`'s index do
    // not cause spurious `index.lock` failures. Drop `metadata_lock` before
    // checking `pi`, touching worktrees, or running hooks.
    let (task, original_status, id, topic) = {
        let _meta_lock = StateLock::acquire_with_timeout(
            &metadata_lock_path(&opened.common_dir),
            Duration::from_secs(30),
        )
        .map_err(|e| WorkflowError::Message(e.to_string()))?;
        let fresh_store = TaskStore::open(opened, env)?;
        store.head_id = fresh_store.head_id;
        store.config = fresh_store.config;
        store.checked_out = fresh_store.checked_out;

        // Read and validate the task BEFORE checking `pi` on PATH.
        let task = store.read_working(number)?;
        let original_status = task.status.clone();
        let id = task.id();
        let topic = resolve_task_destination(&task, &store.config)?;
        // Validate `tasks/` worktree cleanliness on the ticket path even when
        // `task.status == "active"`.
        let ticket_rel = store.relative_path(&task);
        store.require_clean(&[&ticket_rel])?;
        (task, original_status, id, topic)
    };

    let pi_exe = find_executable_in_path("pi", std::env::var_os("PATH").as_deref(), &scope)
        .ok_or_else(|| WorkflowError::Message("pi executable not found on PATH".to_string()))?;

    let saved = read_task_session(&state_dir, number)?;

    let mut opened_log = false;
    let log_path = run_log_path(&state_dir, number);

    let (wt_path, source_head_id, branch) = match find_checkout(
        opened,
        cwd,
        env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
        number,
        custom_worktree,
        saved.as_ref(),
    )? {
        Some(source) => {
            if source.name.is_none() {
                return Err(WorkflowError::Message(format!(
                    "{} is the primary checkout; put the task branch in a linked worktree to run Pi",
                    paths.format_path(&source.work_dir)
                )));
            }
            if !source.work_dir.starts_with(&scope) {
                return Err(WorkflowError::Message(format!(
                    "task checkout {} is outside repository container {}; move the checkout into the container before launching Pi",
                    paths.format_path(&source.work_dir),
                    paths.format_path(&scope)
                )));
            }
            // Reusing a checkout skips post-checkout, not hooks config validation.
            revalidate_task_checkout(
                &source.work_dir,
                &source.git_dir,
                &source.common_dir,
                source.head.branch.as_deref(),
                env,
                &paths,
            )?;

            let branch = source
                .head
                .branch
                .unwrap_or_else(|| task_branch_name(&store.config.task_branch_prefix, &id));
            (source.work_dir, source.head.id, branch)
        }
        None => {
            if !interactive {
                if let Some(ps) = prog_status.as_deref_mut() {
                    ps.working(out);
                }
            }
            let created = ensure_task_worktree(opened, env, store, &task, None, sig_env)?;
            let wt_open = open_fail_closed(&created, env, &OpenHooks::default())?;
            let head = read_head(&wt_open)?;
            let canonical = resolve_canonical_path(&created)?;
            let branch = head
                .branch
                .clone()
                .unwrap_or_else(|| task_branch_name(&store.config.task_branch_prefix, &id));
            if let Some(det) = detached.as_deref_mut() {
                if !opened_log {
                    det.switch_log(&log_path).map_err(WorkflowError::Message)?;
                    opened_log = true;
                }
            }
            let zero_oid = gix::ObjectId::null(wt_open.repo.object_hash()).to_string();
            let base_oid = head
                .id
                .map(|oid| oid.to_string())
                .unwrap_or_else(|| zero_oid.clone());
            let hook_res = {
                let err_target: &mut dyn Write =
                    match detached.as_deref_mut().and_then(|d| d.log_file.as_mut()) {
                        Some(f) => f,
                        None => err,
                    };
                run_hook_if_present_streaming(
                    &wt_open,
                    env,
                    "post-checkout",
                    &[&zero_oid, &base_oid, "1"],
                    err_target,
                )
            };
            let validation_res = match hook_res {
                Ok(true) => {
                    // A successful post-checkout hook may mutate repository or
                    // worktree configuration or the checkout itself; revalidate
                    // without rerunning it.
                    revalidate_task_checkout(
                        &canonical,
                        &wt_open.git_dir,
                        &wt_open.common_dir,
                        head.branch.as_deref(),
                        env,
                        &paths,
                    )
                }
                Ok(false) => Ok(()),
                Err(hook_err) => Err(hook_err),
            };
            if let Err(hook_err) = validation_res {
                let mut blocked_session = TaskSessionRecord {
                    worktree: canonical.to_string_lossy().into_owned(),
                    branch: branch.clone(),
                    ..Default::default()
                };
                return Err(record_launch_blocked(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &canonical,
                    &mut blocked_session,
                    hook_err,
                    sig_env,
                    &paths,
                ));
            }
            if !canonical.starts_with(&scope) {
                return Err(WorkflowError::Message(format!(
                    "task checkout {} is outside repository container {}; move the checkout into the container before launching Pi",
                    paths.format_path(&canonical),
                    paths.format_path(&scope)
                )));
            }
            (canonical, head.id, branch)
        }
    };

    // Launch Pi from the repository container (`parent(common_dir)`) so sandboxes
    // like `nono` grant access to `.git/`, `AGENTS.md`, and the task worktree,
    // while the Pi session header sets Pi's working directory to `wt_path`!
    let mut session = prepare_pi_session(
        &state_dir,
        &scope,
        &wt_path,
        &branch,
        number,
        env.home.as_deref(),
        pi_dirs,
    )?;
    let mut run_lock = StateLock::try_exclusive(&run_lock_path(&state_dir, number))
        .map_err(|e| WorkflowError::Message(e.to_string()))?;

    if let Some(det) = detached.as_deref_mut() {
        if !opened_log {
            det.switch_log(&log_path).map_err(WorkflowError::Message)?;
        }
    }

    // Mark active while running.
    store.commit_status_for_topic(number, "active", None, None, sig_env)?;

    session.start_run(SystemTime::now());
    session.reason.clear();
    if let Err(e) = write_task_session(&state_dir, number, &session) {
        session.started_at.clear();
        session.pid = None;
        drop(run_lock);
        return Err(record_launch_blocked(
            store,
            &state_dir,
            number,
            &id,
            &wt_path,
            &mut session,
            e,
            sig_env,
            &paths,
        ));
    }

    let mut args = vec![
        pi_exe.to_string_lossy().into_owned(),
        "--session".to_string(),
        session.session_file.clone(),
    ];
    if !interactive {
        args.push("--mode".to_string());
        args.push("json".to_string());
    }
    if let Some(m) = model_opt {
        args.push("--model".to_string());
        args.push(user_cfg.resolve_model(m));
    }
    let colocated_jj = has_colocated_jj(opened);
    let prompt = launch_prompt(&task, interactive, prompt_opt, colocated_jj);
    args.push("--".to_string());
    args.push(prompt);

    let extra_env = vec![
        ("TASKS_ID".to_string(), id.clone()),
        ("TASKS_NUMBER".to_string(), number.to_string()),
        ("TASKS_VCS".to_string(), "git".to_string()),
    ];

    let wt_disp = paths.format_path(&wt_path);
    let session_disp = paths.format(&session.session_file);
    {
        let err_target: &mut dyn Write =
            match detached.as_deref_mut().and_then(|d| d.log_file.as_mut()) {
                Some(f) => f,
                None => err,
            };
        let _ = writeln!(
            err_target,
            "{}\nTopic: {}\nCheckout: {}\nSession: {}",
            err_pres.task(&id, &task.title, ": "),
            err_pres.inline(&topic),
            err_pres.inline(&wt_disp),
            err_pres.inline(&session_disp),
        );
        let _ = err_target.flush();
    }

    if let Some(det) = detached.as_deref_mut() {
        if !det.ready.is_sent() {
            let info = DetachedLaunch {
                task_id: id.clone(),
                title: task.title.clone(),
                topic: topic.clone(),
                checkout: wt_path.display().to_string(),
                session: session.session_file.clone(),
                log: det.ready.log_path.clone(),
                pid: std::process::id(),
            };
            if let Err(e) = det.ready.report_success(info) {
                session.finish_run(SystemTime::now());
                let _ = write_task_session(&state_dir, number, &session);
                drop(run_lock);
                return Err(record_launch_blocked(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    format!("handoff to launcher failed: {e}"),
                    sig_env,
                    &paths,
                ));
            }
        }
    }

    if !interactive {
        if let Some(ps) = prog_status {
            ps.working(out);
        }
    }

    let loan = task_lock
        .lock
        .lend_cloexec()
        .map_err(|e| WorkflowError::Message(e.to_string()))?;
    let live = run_lock
        .lend_cloexec()
        .map_err(|e| WorkflowError::Message(e.to_string()))?;
    task_lock.release_on_drop = false;

    if interactive {
        let outcome =
            run_interactive_detailed_with_files(&args, Some(&scope), &extra_env, vec![loan, live]);
        session.finish_run(SystemTime::now());
        let _ = write_task_session(&state_dir, number, &session);
        match outcome {
            InteractiveOutcome::Exited(0) => {
                drop(run_lock);
            }
            InteractiveOutcome::Exited(code) => {
                drop(run_lock);
                return Err(record_launch_blocked_with_code(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    code,
                    format!("Pi exited with status {code}"),
                    sig_env,
                    &paths,
                ));
            }
            InteractiveOutcome::Signaled(sig) => {
                drop(run_lock);
                return Err(record_launch_blocked_with_code(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    128 + sig,
                    format!("Pi exited with status {}", -sig),
                    sig_env,
                    &paths,
                ));
            }
            InteractiveOutcome::Interrupted(sig) => {
                drop(run_lock);
                let _ = record_launch_blocked(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    format!("Pi interrupted: {}", signal_name(sig)),
                    sig_env,
                    &paths,
                );
                return Err(WorkflowError::Interrupted(sig));
            }
            InteractiveOutcome::SpawnError { code, message } => {
                run_lock.release();
                task_lock.release_on_drop = true;
                return Err(record_launch_blocked_with_code(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    code,
                    message,
                    sig_env,
                    &paths,
                ));
            }
            InteractiveOutcome::WaitError { message } => {
                drop(run_lock);
                return Err(record_launch_blocked(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    message,
                    sig_env,
                    &paths,
                ));
            }
        }
    } else {
        // Non-interactive `tasks run`: `stdin = /dev/null`, `stdout = pipe`
        // parsed as JSON events with 1 MiB line cap, `stderr = inherit`,
        // `setsid = true`, SIGINT/SIGTERM forwarding to `-child_pid` with
        // 1s grace + SIGKILL, and process-group exit verification.
        let mut progress = PiJsonProgress::default();
        let outcome =
            run_group_piped_stdout(&args, Some(&scope), &extra_env, vec![loan, live], |chunk| {
                progress.push_bytes(chunk, out, out_pres)
            });
        progress.finish(out, out_pres);

        let release_locks = matches!(
            outcome,
            GroupPipedOutcome::Exited(_)
                | GroupPipedOutcome::Signaled(_)
                | GroupPipedOutcome::SpawnError { .. }
        );
        task_lock.release_on_drop = release_locks;
        session.finish_run(SystemTime::now());
        let _ = write_task_session(&state_dir, number, &session);
        if release_locks {
            run_lock.release();
        } else {
            drop(run_lock);
        }

        // Failure-reason precedence:
        // 1. Signal interruption
        // 2. Process group still running / spawn or wait error / non-zero exit code
        // 3. `progress.failure` (`stopReason: error/aborted/length`)
        // 4. `needs_attention(progress.summary)`
        match outcome {
            GroupPipedOutcome::Interrupted(sig) => {
                let _ = record_launch_blocked(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    format!("Pi interrupted: {}", signal_name(sig)),
                    sig_env,
                    &paths,
                );
                return Err(WorkflowError::Interrupted(sig));
            }
            GroupPipedOutcome::GroupStillRunning => {
                return Err(record_launch_blocked(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    "external command exited but its process group still has running tools; stop them before continuing"
                        .to_string(),
                    sig_env,
                    &paths,
                ));
            }
            GroupPipedOutcome::SpawnError { code, message } => {
                return Err(record_launch_blocked_with_code(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    code,
                    message,
                    sig_env,
                    &paths,
                ));
            }
            GroupPipedOutcome::WaitError { message } => {
                return Err(record_launch_blocked(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    message,
                    sig_env,
                    &paths,
                ));
            }
            GroupPipedOutcome::Exited(code) if code != 0 => {
                return Err(record_launch_blocked_with_code(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    code,
                    format!("Pi exited with status {code}"),
                    sig_env,
                    &paths,
                ));
            }
            GroupPipedOutcome::Signaled(sig) => {
                return Err(record_launch_blocked_with_code(
                    store,
                    &state_dir,
                    number,
                    &id,
                    &wt_path,
                    &mut session,
                    128 + sig,
                    format!("Pi exited with status {}", -sig),
                    sig_env,
                    &paths,
                ));
            }
            GroupPipedOutcome::Exited(_) => {}
        }

        if !progress.failure.is_empty() {
            return Err(record_launch_blocked(
                store,
                &state_dir,
                number,
                &id,
                &wt_path,
                &mut session,
                progress.failure,
                sig_env,
                &paths,
            ));
        }
        if needs_attention(&progress.summary) {
            return Err(record_launch_blocked(
                store,
                &state_dir,
                number,
                &id,
                &wt_path,
                &mut session,
                progress.summary,
                sig_env,
                &paths,
            ));
        }
        session.summary = short_result(&progress.summary);
        let _ = write_task_session(&state_dir, number, &session);
    }

    // Inspect task checkout state after Pi exits cleanly.
    let wt_open = match open_fail_closed(&wt_path, env, &OpenHooks::default()) {
        Ok(o) => o,
        Err(e) => {
            return Err(record_launch_blocked(
                store,
                &state_dir,
                number,
                &id,
                &wt_path,
                &mut session,
                e,
                sig_env,
                &paths,
            ));
        }
    };
    let head = match read_head(&wt_open) {
        Ok(h) => h,
        Err(e) => {
            return Err(record_launch_blocked(
                store,
                &state_dir,
                number,
                &id,
                &wt_path,
                &mut session,
                e,
                sig_env,
                &paths,
            ));
        }
    };
    if head.branch.as_deref() != Some(branch.as_str()) {
        return Err(record_launch_blocked(
            store,
            &state_dir,
            number,
            &id,
            &wt_path,
            &mut session,
            "Pi changed the task branch; switch back to the task branch and inspect the checkout"
                .to_string(),
            sig_env,
            &paths,
        ));
    }
    if let Err(e) = require_clean_worktree(&wt_open) {
        return Err(record_launch_blocked(
            store,
            &state_dir,
            number,
            &id,
            &wt_path,
            &mut session,
            e,
            sig_env,
            &paths,
        ));
    }

    let head_id = head.id.ok_or_else(|| {
        record_launch_blocked(
            store,
            &state_dir,
            number,
            &id,
            &wt_path,
            &mut session,
            format!("task branch {branch} has no commit"),
            sig_env,
            &paths,
        )
    })?;

    // Re-open fresh metadata from `refs/heads/tasks` so mid-run retargets
    // (such as `Topic:` or `default_target_branch` changes while Pi ran) are
    // caught before ancestry checks or status updates.
    let fresh_store = TaskStore::open(opened, env)?;
    store.head_id = fresh_store.head_id;
    store.config = fresh_store.config;
    store.checked_out = fresh_store.checked_out;

    let current_task = store.read_working(number)?;
    let _ = crate::store::parse_status(&current_task.content)?;
    let default_target = store.config.default_target_branch.clone();
    let current_topic = resolve_task_destination(&current_task, &store.config)?;
    if current_topic != topic {
        return Err(WorkflowError::Message(format!(
            "{id}: topic changed during the run from {topic:?} to {current_topic:?}; review and retry with `tasks merge {number}`"
        )));
    }

    let base = match resolve_destination_tip(opened, &topic, &default_target) {
        Ok(id) => id,
        Err(e) => {
            return Err(record_launch_blocked(
                store,
                &state_dir,
                number,
                &id,
                &wt_path,
                &mut session,
                e,
                sig_env,
                &paths,
            ));
        }
    };
    let included = is_ancestor(opened, head_id, base)?;

    if included && Some(head_id) == source_head_id {
        if interactive {
            match original_status.as_str() {
                "open" | "blocked" | "active" => {
                    return Err(record_launch_blocked(
                        store,
                        &state_dir,
                        number,
                        &id,
                        &wt_path,
                        &mut session,
                        "Pi exited without implementation commits; run again to continue, or close if no changes are needed".to_string(),
                        sig_env,
                        &paths,
                    ));
                }
                "merged" | "done" => {
                    store.commit_status_for_topic(
                        number,
                        &original_status,
                        None,
                        Some(&topic),
                        sig_env,
                    )?;
                    out_pres.print_task_headline(
                        out,
                        &id,
                        &task.title,
                        "ℹ️",
                        "",
                        &format!(
                            " {}.",
                            out_pres.paint(
                                &format!("remains {original_status} without new changes"),
                                "1;36"
                            )
                        ),
                    );
                    let _ = writeln!(
                        out,
                        "Checkout: {}; session: {}",
                        out_pres.inline(&wt_disp),
                        out_pres.inline(&session_disp),
                    );
                    return Ok(());
                }
                _ => {}
            }
        }
        let note = if session.summary.is_empty() {
            "Pi exited successfully without new implementation changes.".to_string()
        } else {
            safe_run_result_note(&session.summary)
        };
        store.commit_status_for_topic(number, "closed", Some(&note), Some(&topic), sig_env)?;
        out_pres.print_task_headline(
            out,
            &id,
            &task.title,
            "✅",
            "",
            &format!(" {}.", out_pres.paint("closed without changes", "1;32")),
        );
        let _ = writeln!(
            out,
            "Checkout: {}; session: {}",
            out_pres.inline(&wt_disp),
            out_pres.inline(&session_disp),
        );
        return Ok(());
    }

    if interactive || no_merge {
        store.commit_status_for_topic(number, "done", None, Some(&topic), sig_env)?;
        out_pres.print_task_headline(
            out,
            &id,
            &task.title,
            "✅",
            "",
            &format!(" {}.", out_pres.paint("ready for review", "1;32")),
        );
        let _ = writeln!(
            out,
            "Checkout: {}; session: {}",
            out_pres.inline(&wt_disp),
            out_pres.inline(&session_disp),
        );
        return Ok(());
    }

    let err_target: &mut dyn Write = match detached.and_then(|d| d.log_file.as_mut()) {
        Some(f) => f,
        None => err,
    };
    merge_task_locked(
        opened,
        env,
        store,
        cwd,
        number,
        Some(&wt_path),
        Some(&topic),
        sig_env,
        out,
        err_target,
        out_pres,
        err_pres,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styled_pres() -> Presentation {
        Presentation::new(true, None, Some("xterm-256color"), 120)
    }

    #[test]
    fn pi_json_progress_tool_events_and_missing_tool_name() {
        let mut progress = PiJsonProgress::default();
        let mut out = Vec::new();
        let stream = concat!(
            "{\"type\":\"tool_execution_start\",\"toolName\":\"bash\"}\n",
            "{\"type\":\"tool_execution_start\"}\n",
            "{\"type\":\"tool_execution_start\",\"toolName\":\"\\u001b[31mread\\u001b[0m\"}\n",
            "{\"type\":\"tool_execution_end\",\"toolName\":\"bash\",\"isError\":false}\n",
            "{\"type\":\"tool_execution_end\",\"toolName\":\"bash\"}\n",
            "{\"type\":\"tool_execution_end\",\"toolName\":\"bash\",\"isError\":true}\n",
            "{\"type\":\"tool_execution_end\",\"isError\":true}\n",
        );
        progress.push_bytes(stream.as_bytes(), &mut out, Presentation::default());
        progress.finish(&mut out, Presentation::default());

        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "Running bash...\n",
                "Running ...\n",
                "Running read...\n",
                "bash reported an error (see `tasks tail`).\n",
                " reported an error (see `tasks tail`).\n",
            )
        );
    }

    #[test]
    fn pi_json_progress_message_end_roles_stop_reasons_and_ansi_needs_attention() {
        let mut progress = PiJsonProgress::default();
        let mut out = Vec::new();

        // Non-assistant role is ignored and does not touch summary or failure.
        let user_msg = "{\"type\":\"message_end\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"ignored\"}]}}\n";
        progress.push_bytes(user_msg.as_bytes(), &mut out, styled_pres());
        assert!(out.is_empty());
        assert!(progress.summary.is_empty());

        // stopReason with explicit errorMessage sets failure.
        let err_msg = "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"stopReason\":\"error\",\"errorMessage\":\"rate limited\",\"content\":[{\"type\":\"text\",\"text\":\"first\"},{\"type\":\"thinking\",\"thinking\":\"skip\"},{\"type\":\"text\",\"text\":\"second\"}]}}\n";
        progress.push_bytes(err_msg.as_bytes(), &mut out, styled_pres());
        assert_eq!(progress.failure, "rate limited");
        assert_eq!(progress.summary, "first\nsecond");

        // stopReason without errorMessage falls back to "Pi stopped: <reason>".
        let len_msg = "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"stopReason\":\"length\",\"content\":[]}}\n";
        progress.push_bytes(len_msg.as_bytes(), &mut out, styled_pres());
        assert_eq!(progress.failure, "Pi stopped: length");
        assert!(progress.summary.is_empty());

        // Subsequent normal assistant message clears failure and highlights ANSI-stripped Needs attention:.
        let attn_msg = "{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"stopReason\":\"stop\",\"content\":[{\"type\":\"text\",\"text\":\"  \\u001b[1mNeeds attention:\\u001b[0m blocked after ANSI  \"}]}}\n";
        progress.push_bytes(attn_msg.as_bytes(), &mut out, styled_pres());
        progress.finish(&mut out, styled_pres());

        assert!(progress.failure.is_empty());
        assert_eq!(progress.summary, "Needs attention: blocked after ANSI");
        assert!(needs_attention(&progress.summary));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "first\nsecond\n",
                "\x1b[1;4mNeeds attention:\x1b[0m blocked after ANSI\n",
            )
        );
    }

    #[test]
    fn pi_json_progress_skips_over_1mib_lines_and_parses_subsequent_events() {
        let mut progress = PiJsonProgress::default();
        let mut out = Vec::new();
        let big_payload = "x".repeat(PI_PROGRESS_MAX_LINE + 64);
        let stream = format!(
            "{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"{big_payload}\"}}]}}}}\n\
             {{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Survived oversized line.\"}}]}}}}\n"
        );

        // Push in arbitrary small chunks to test buffered skip state across chunk boundaries.
        for chunk in stream.as_bytes().chunks(8192) {
            progress.push_bytes(chunk, &mut out, Presentation::default());
        }
        progress.finish(&mut out, Presentation::default());

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Survived oversized line.\n"
        );
        assert_eq!(progress.summary, "Survived oversized line.");

        // Unterminated oversized line is dropped cleanly by finish().
        let mut progress2 = PiJsonProgress::default();
        let mut out2 = Vec::new();
        progress2.push_bytes(big_payload.as_bytes(), &mut out2, Presentation::default());
        progress2.finish(&mut out2, Presentation::default());
        assert!(out2.is_empty());
        assert!(progress2.summary.is_empty());
    }

    #[test]
    fn pi_json_progress_handles_chunked_crlf_invalid_lines_and_unterminated_finish() {
        let mut progress = PiJsonProgress::default();
        let mut out = Vec::new();

        // Invalid UTF-8, invalid JSON, and unrelated event types are ignored.
        progress.push_bytes(
            b"\xff\xfe\"message_end\"\n",
            &mut out,
            Presentation::default(),
        );
        progress.push_bytes(
            b"{\"type\":\"message_end\" broken json\n{\"type\":\"other\"}\n",
            &mut out,
            Presentation::default(),
        );

        // Split a CRLF-terminated event and a final unterminated event across tiny chunks.
        let line1 = b"{\"type\":\"tool_execution_start\",\"toolName\":\"edit\"}\r\n";
        let line2 = b"{\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Final line\"}]}}";
        for &b in line1.iter().chain(line2.iter()) {
            progress.push_bytes(&[b], &mut out, Presentation::default());
        }
        progress.finish(&mut out, Presentation::default());

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Running edit...\nFinal line\n"
        );
        assert_eq!(progress.summary, "Final line");
    }

    #[test]
    fn needs_attention_matches_case_insensitively_at_prefix_only() {
        assert!(needs_attention("Needs attention: details"));
        assert!(needs_attention("needs attention: lowercase"));
        assert!(needs_attention("NEEDS ATTENTION:"));
        assert!(!needs_attention("Needs attention"));
        assert!(!needs_attention("Prefix Needs attention: mid"));
        assert!(!needs_attention(""));
    }

    #[test]
    fn short_result_truncates_by_unicode_scalar_count_after_stripping_ansi() {
        assert_eq!(
            short_result("  \x1b[1mDone\x1b[0m  "),
            "Done",
            "short text should be trimmed and ANSI-stripped"
        );

        // Exactly 1200 multibyte Unicode scalar values must not be truncated.
        let exact_1200 = "é".repeat(1200);
        let styled_1200 = format!("\x1b[32m{exact_1200}\x1b[0m");
        assert_eq!(short_result(&styled_1200), exact_1200);

        // 1500 multibyte scalar values truncate to 1200 plus footer.
        let over_1200 = "é".repeat(1500);
        let expected = format!("{exact_1200}\n(See the session for the rest.)");
        assert_eq!(short_result(&over_1200), expected);
    }

    #[test]
    fn safe_run_result_note_fences_only_when_conflict_markers_present() {
        assert_eq!(safe_run_result_note("Plain summary."), "Plain summary.");
        let with_conflict = "<<<<<<< HEAD\n```\nours\n=======\ntheirs\n>>>>>>> branch";
        assert_eq!(
            safe_run_result_note(with_conflict),
            format!("````text\n{with_conflict}\n````")
        );
    }

    fn sample_task() -> Task {
        Task {
            number: 7,
            title: "Sample task".to_string(),
            status: "open".to_string(),
            path: "/repo/tasks/DEMO-7 Sample task.md".to_string(),
            archived: false,
            content: String::new(),
            activity: Vec::new(),
        }
    }

    #[test]
    fn launch_prompt_includes_git_not_jj_guard_only_for_colocated_jj() {
        let task = sample_task();

        for interactive in [false, true] {
            let plain = launch_prompt(&task, interactive, None, false);
            assert!(
                !plain.contains("Jujutsu") && !plain.contains("`.jj/`"),
                "plain Git prompt (interactive={interactive}) should omit jj warning: {plain}"
            );

            let colocated = launch_prompt(&task, interactive, Some("Extra hint"), true);
            assert!(
                colocated.contains("Git linked worktree, not a Jujutsu workspace"),
                "colocated prompt (interactive={interactive}) missing worktree statement: {colocated}"
            );
            assert!(
                colocated.contains("Use `git` -- never `jj` -- for status, diffs, and commits"),
                "colocated prompt (interactive={interactive}) missing git-not-jj rule: {colocated}"
            );
            assert!(
                colocated.contains("`.jj/`"),
                "colocated prompt (interactive={interactive}) missing parent .jj/ explanation: {colocated}"
            );
            let jj_pos = colocated.find("Jujutsu").unwrap();
            let hint_pos = colocated
                .find("Additional instructions for this run:")
                .unwrap();
            assert!(
                jj_pos < hint_pos,
                "jj guard should appear before additional run instructions: {colocated}"
            );
        }
    }
}
