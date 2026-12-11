use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use crate::config::UserConfig;
use crate::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use crate::inspect::read_head;
use crate::process::{
    GroupPipedOutcome, InteractiveOutcome, run_group_piped_stdout,
    run_interactive_detailed_with_files, signal_name,
};
use crate::state::{StateLock, ensure_state_dir, repo_state_dir};
use crate::store::{
    BRANCH as STORE_BRANCH, Task, TaskStore, has_merge_conflict, resolve_task_destination,
};
use crate::terminal::{Presentation, ProgramStatus};
use crate::transactions::{SignatureEnv, branch_signatures};

use super::WorkflowError;
use super::detached::{DetachedLaunch, DetachedRuntime};
use super::hooks::run_hook_if_present_streaming;
use super::merge::{
    merge_task_locked, require_clean_worktree, resolve_destination_tip, short_result,
};
use super::parallel::{find_executable_in_path, run_log_path};
use super::sessions::{
    TaskSessionRecord, acquire_task_lock, prepare_pi_session, read_task_session, run_lock_path,
    write_task_session,
};
use super::worktrees::{
    ensure_task_worktree, find_checkout, is_ancestor, resolve_canonical_path, task_branch_name,
};

fn launch_prompt(task: &Task, interactive: bool, hint: Option<&str>) -> String {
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
) -> WorkflowError {
    record_launch_blocked_with_code(
        store, state_dir, number, id, wt_path, session, 1, reason, sig_env,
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
) -> WorkflowError {
    session.reason = short_result(&reason);
    let _ = write_task_session(state_dir, number, session);
    let _ = store.commit_status_for_topic(number, "blocked", None, None, sig_env);
    let message = format!(
        "{id} needs attention: {reason}\nCheckout: {}; session: {}\nContinue with `tasks run {number}`",
        wt_path.display(),
        session.session_file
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
    user_cfg: &UserConfig,
    number: usize,
    interactive: bool,
    model_opt: Option<&str>,
    prompt_opt: Option<&str>,
    custom_worktree: Option<&Path>,
    no_merge: bool,
    sig_env: &SignatureEnv,
    pi_coding_agent_dir: Option<&Path>,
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
        user_cfg,
        number,
        interactive,
        model_opt,
        prompt_opt,
        custom_worktree,
        no_merge,
        sig_env,
        pi_coding_agent_dir,
        out,
        err,
        out_pres,
        err_pres,
        prog_status,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn launch_pi_with_detached(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    user_cfg: &UserConfig,
    number: usize,
    interactive: bool,
    model_opt: Option<&str>,
    prompt_opt: Option<&str>,
    custom_worktree: Option<&Path>,
    no_merge: bool,
    sig_env: &SignatureEnv,
    pi_coding_agent_dir: Option<&Path>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    out_pres: Presentation,
    err_pres: Presentation,
    mut prog_status: Option<&mut ProgramStatus>,
    mut detached: Option<&mut DetachedRuntime>,
) -> Result<(), WorkflowError> {
    let _ = branch_signatures(opened, env, STORE_BRANCH, sig_env)?;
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
        lock: acquire_task_lock(&state_dir, &store.config.prefix, number)
            .map_err(WorkflowError::Message)?,
        release_on_drop: true,
    };

    // Re-open fresh metadata from `refs/heads/tasks` after acquiring the task
    // lock so concurrent commits or multi-task launches do not act on a stale
    // `TaskStore` snapshot.
    let fresh_store = TaskStore::open(opened, env)?;
    store.head_id = fresh_store.head_id;
    store.config = fresh_store.config;
    store.checked_out = fresh_store.checked_out;

    // Read and validate the task BEFORE checking `pi` on PATH (matching Go launch.go).
    let task = store.read_working(number)?;
    let original_status = task.status.clone();
    let id = task.id();
    let topic = resolve_task_destination(&task, &store.config)?;
    // Validate `tasks/` worktree cleanliness on the ticket path even when
    // `task.status == "active"`.
    let ticket_rel = store.relative_path(&task);
    store.require_clean(&[&ticket_rel])?;

    let pi_exe = find_executable_in_path("pi", std::env::var_os("PATH").as_deref(), &scope)
        .ok_or_else(|| WorkflowError::Message("pi executable not found on PATH".to_string()))?;

    let saved = read_task_session(&state_dir, number)?;
    let cwd = opened
        .work_dir
        .as_deref()
        .unwrap_or(opened.common_dir.as_path());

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
                    source.work_dir.display()
                )));
            }
            if !source.work_dir.starts_with(&scope) {
                return Err(WorkflowError::Message(format!(
                    "task checkout {} is outside repository container {}; move the checkout into the container before launching Pi",
                    source.work_dir.display(),
                    scope.display()
                )));
            }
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
            if let Err(hook_err) = hook_res {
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
                ));
            }
            if !canonical.starts_with(&scope) {
                return Err(WorkflowError::Message(format!(
                    "task checkout {} is outside repository container {}; move the checkout into the container before launching Pi",
                    canonical.display(),
                    scope.display()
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
        pi_coding_agent_dir,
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
    let prompt = launch_prompt(&task, interactive, prompt_opt);
    args.push("--".to_string());
    args.push(prompt);

    let extra_env = vec![
        ("TASKS_ID".to_string(), id.clone()),
        ("TASKS_NUMBER".to_string(), number.to_string()),
    ];

    let wt_disp = wt_path.display().to_string();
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
            err_pres.inline(&session.session_file),
        );
        let _ = err_target.flush();
    }

    if let Some(det) = detached.as_deref_mut() {
        if !det.ready.is_sent() {
            let info = DetachedLaunch {
                task_id: id.clone(),
                title: task.title.clone(),
                topic: topic.clone(),
                checkout: wt_disp.clone(),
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
                ));
            }
        }
    } else {
        // Non-interactive `tasks run`: match Go `main` (`stdin = /dev/null`,
        // `stdout = pipe` parsed as JSON events with 1 MiB line cap,
        // `stderr = inherit`, `setsid = true`, SIGINT/SIGTERM forwarding to
        // `-child_pid` with 1s grace + SIGKILL, and RequireGroupExit).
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

        // Failure-reason precedence matches Go `internal/cli/launch.go:328-338`:
        // 1. Signal interruption (`ctx.Err() != nil`)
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
            ));
        }
        session.summary = short_result(&progress.summary);
        let _ = write_task_session(&state_dir, number, &session);
    }

    // Inspect task checkout state after Pi exits cleanly, matching Go `launch.go`.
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
                        out_pres.inline(&session.session_file),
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
            out_pres.inline(&session.session_file),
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
            out_pres.inline(&session.session_file),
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
