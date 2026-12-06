use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::UserConfig;
use crate::discovery::{
    ConfigScope, DiscoveryEnv, OpenHooks, OpenedRepository, expand_config_path, open_fail_closed,
    parse_git_bool,
};
use crate::inspect::{
    ExpectedWorktreePaths, read_head, reference_exact, references_with_prefix, remove_worktree,
    require_idle, status_and_index_audit,
};
use crate::process::{format_failure, run_captured, run_interactive, split_words};
use crate::query::format_utc_rfc3339;
use crate::safe_fs::{
    create_private_temp_dir, open_regular_file, read_bounded_regular_file, write_private_new_file,
};
use crate::signing::{parse_signing_policy, sign_payload, verify_merge_signature};
use crate::sparse_merge::merge_clean_into_index;
use crate::state::{StateLock, atomic_write, repo_state_dir};
use crate::store::{
    Task, TaskStore, append_note, format_id, parse_number, parse_topic, with_status,
};
use crate::tail::{ActivityTracker, now_unix_secs, validate_header};
use crate::transactions::{
    RefTransaction, SignatureEnv, commit_buffer, evaluate_branch_config, extract_commit_signature,
    merge_would_keep_tree, resolve_signatures_from_records, write_signed_commit,
};
use crate::worktrees::{
    ActorSignature, add_attached_worktree, add_detached_worktree_with_committer, list_worktrees,
};

pub fn task_branch_name(id: &str) -> String {
    format!("refs/heads/task/{}", id.to_ascii_lowercase())
}

pub fn task_worktree_name(id: &str) -> String {
    id.to_ascii_lowercase()
}

pub fn default_task_worktree_dir(opened: &OpenedRepository, id: &str) -> PathBuf {
    let parent = opened
        .common_dir
        .parent()
        .unwrap_or(opened.common_dir.as_path());
    parent.join("agent-worktrees").join(id.to_ascii_lowercase())
}

/// Find an existing linked worktree checked out to `refs/heads/task/<id>`, if any.
pub fn find_task_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    id: &str,
) -> Result<Option<(String, PathBuf)>, String> {
    let want_branch = task_branch_name(id);
    for wt in list_worktrees(opened)? {
        if wt.invalid_reason.is_some() {
            continue;
        }
        if let Ok(wt_open) = open_fail_closed(&wt.path, env, &OpenHooks::default()) {
            if let Ok(head) = read_head(&wt_open) {
                if head.branch.as_deref() == Some(want_branch.as_str()) {
                    return Ok(Some((wt.name, wt.path)));
                }
            }
        }
    }
    Ok(None)
}

/// Ensure the task branch and linked worktree exist, starting from `topic` (or
/// `default_target_branch`) if newly created.
pub fn ensure_task_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
    task: &Task,
    custom_worktree: Option<&Path>,
    sig_env: &SignatureEnv,
) -> Result<PathBuf, String> {
    let id = task.id();
    if let Some(custom) = custom_worktree {
        if custom.exists() {
            return Ok(custom.to_path_buf());
        }
    } else if let Some((_, existing)) = find_task_worktree(opened, env, &id)? {
        return Ok(existing);
    }

    let branch = task_branch_name(&id);
    let dest_topic =
        parse_topic(&task.content)?.unwrap_or_else(|| store.config.default_target_branch.clone());
    let dest_ref = format!("refs/heads/{dest_topic}");

    // Ensure task branch exists (creating it from dest_ref if absent).
    if reference_exact(opened, &branch).is_err() {
        let base_id = reference_exact(opened, &dest_ref)
            .map_err(|_| format!("target branch {dest_topic:?} does not exist"))?
            .id
            .ok_or_else(|| format!("target branch {dest_topic:?} must not be symbolic"))?;
        let sigs = resolve_signatures_from_records(&opened.effective_records, sig_env)?;
        let mut expected = BTreeMap::new();
        expected.insert(branch.clone(), None);
        let tx = RefTransaction::prepare(
            opened,
            Some(&branch),
            Some(base_id),
            &expected,
            Some(sigs.committer),
            &format!("create task branch {id}"),
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    }

    let wt_path = custom_worktree
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_task_worktree_dir(opened, &id));
    if let Some(parent) = wt_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create worktree parent: {e}"))?;
    }
    add_attached_worktree(opened, env, &task_worktree_name(&id), &wt_path, &branch)?;
    Ok(wt_path)
}

/// Resolve hooks directory matching Git's `core.hooksPath` (ADR-0008):
/// an explicitly empty `core.hooksPath` disables hooks; `~` expands via `HOME`.
pub fn resolve_hooks_dir(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
) -> Result<Option<PathBuf>, String> {
    let mut configured: Option<Option<String>> = None;
    for rec in &opened.effective_records {
        if rec.key == "core.hookspath" {
            configured = Some(rec.value.clone());
        }
    }
    match configured {
        Some(Some(v)) if v.is_empty() => Ok(None), // Empty disables hooks!
        Some(Some(v)) => {
            let expanded = expand_config_path(&v, env.home.as_deref())?;
            if expanded.is_absolute() {
                Ok(Some(expanded))
            } else {
                let base = opened.work_dir.as_deref().unwrap_or(&opened.common_dir);
                Ok(Some(base.join(expanded)))
            }
        }
        Some(None) => Ok(None),
        None => Ok(Some(opened.common_dir.join("hooks"))),
    }
}

/// Run a Git hook if present and executable.
pub fn run_hook_if_present(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    hook_name: &str,
    args: &[&str],
) -> Result<(), String> {
    let Some(hooks_dir) = resolve_hooks_dir(opened, env)? else {
        return Ok(());
    };
    let hook = hooks_dir.join(hook_name);
    let Ok(meta) = fs::symlink_metadata(&hook) else {
        return Ok(());
    };
    use std::os::unix::fs::PermissionsExt;
    if !meta.file_type().is_file() || (meta.permissions().mode() & 0o111 == 0) {
        return Ok(());
    }
    let mut cmd_args = vec![hook.to_string_lossy().into_owned()];
    cmd_args.extend(args.iter().map(|s| (*s).to_owned()));
    let workdir = opened.work_dir.as_deref().unwrap_or(&opened.common_dir);
    let res = run_captured(&cmd_args, Some(workdir), None, None, true);
    if res.code != 0 || res.err.is_some() {
        return Err(format_failure(&cmd_args, &res));
    }
    Ok(())
}

/// Launch the configured interactive editor (`$VISUAL`, `$EDITOR`, or `vi`) on a
/// draft file and return the edited content.
pub fn edit_in_editor(initial: &str, prefix: &str) -> Result<(String, PathBuf), String> {
    let editor_raw = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "vi".to_string());
    let mut cmd = split_words(&editor_raw)?;

    let safe_prefix: String = prefix
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let safe_prefix = if safe_prefix.is_empty() {
        "draft".to_string()
    } else {
        safe_prefix
    };
    let dir = create_private_temp_dir(&std::env::temp_dir(), &format!("tasks-{safe_prefix}-"))
        .map_err(|e| format!("create draft tempdir: {e}"))?;
    let draft = dir.join(format!("{safe_prefix}.md"));
    if let Err(e) = write_private_new_file(&draft, initial.as_bytes()) {
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("write draft: {e}"));
    }
    cmd.push(draft.to_string_lossy().into_owned());

    let code = run_interactive(&cmd, None, &[])?;
    if code != 0 {
        return Err(format!(
            "editor exited with status {code}; draft preserved at {}",
            draft.display()
        ));
    }
    let (bytes, _) = read_bounded_regular_file(&draft, true, 8 << 20)
        .map_err(|e| format!("read edited draft: {e}"))?;
    let text = String::from_utf8(bytes).map_err(|_| {
        format!(
            "edited draft is not UTF-8; preserved at {}",
            draft.display()
        )
    })?;
    Ok((text, draft))
}

/// Remove a temporary draft file created by `edit_in_editor` and its enclosing
/// private temp directory if empty.
pub fn remove_editor_draft(draft: &Path) {
    let _ = fs::remove_file(draft);
    if let Some(parent) = draft.parent() {
        let _ = fs::remove_dir(parent);
    }
}

fn primary_worktree_path(opened: &OpenedRepository) -> Option<PathBuf> {
    if opened.git_dir == opened.common_dir {
        if opened.repo.is_bare() {
            return None;
        }
        return opened.work_dir.clone();
    }
    // Caller is in a linked worktree; inspect shared (non-worktree) config to
    // determine whether the primary repository is bare or has a worktree.
    let mut is_bare = false;
    let mut core_worktree: Option<String> = None;
    for rec in &opened.effective_records {
        if rec.scope == ConfigScope::Worktree {
            continue;
        }
        if rec.key == "core.bare" {
            if let Ok(b) = parse_git_bool(rec.value.as_deref()) {
                is_bare = b;
            }
        } else if rec.key == "core.worktree" {
            core_worktree = rec.value.clone();
        }
    }
    if is_bare {
        return None;
    }
    if let Some(wt) = core_worktree.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(wt);
        return Some(if p.is_absolute() {
            p
        } else {
            opened.common_dir.join(p)
        });
    }
    if opened.common_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
        return opened.common_dir.parent().map(Path::to_path_buf);
    }
    None
}

/// Locate any primary or linked worktree currently checked out to `dest_ref`.
/// Fails closed if any linked worktree registration is invalid or if `dest_ref`
/// is checked out in multiple worktrees.
fn find_destination_checkout(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    dest_ref: &str,
    topic: &str,
) -> Result<Option<OpenedRepository>, String> {
    let mut matched: Option<OpenedRepository> = None;

    if let Some(primary_wd) = primary_worktree_path(opened) {
        let primary_open = open_fail_closed(&primary_wd, env, &OpenHooks::default())
            .map_err(|e| format!("inspect primary checkout {}: {e}", primary_wd.display()))?;
        if primary_open.git_dir == opened.common_dir
            && primary_open.common_dir == opened.common_dir
            && !primary_open.repo.is_bare()
            && primary_open.work_dir.is_some()
        {
            let head = read_head(&primary_open)?;
            if head.branch.as_deref() == Some(dest_ref) {
                matched = Some(primary_open);
            }
        }
    }

    for wt in list_worktrees(opened)? {
        if let Some(ref reason) = wt.invalid_reason {
            return Err(format!(
                "cannot locate {topic} with invalid checkout {} ({reason}); inspect `git worktree list`",
                wt.path.display()
            ));
        }
        let wt_open = open_fail_closed(&wt.path, env, &OpenHooks::default())
            .map_err(|e| format!("inspect linked checkout {}: {e}", wt.path.display()))?;
        if wt_open.common_dir != opened.common_dir {
            continue;
        }
        let head = read_head(&wt_open)?;
        if head.branch.as_deref() == Some(dest_ref) {
            if matched.is_some() {
                return Err(format!(
                    "{topic} is checked out in multiple worktrees; resolve this before merging"
                ));
            }
            matched = Some(wt_open);
        }
    }

    Ok(matched)
}

fn preflight_destination_checkout(dest_open: &OpenedRepository, topic: &str) -> Result<(), String> {
    let dest_wd = dest_open.work_dir.as_deref().unwrap_or(&dest_open.git_dir);
    require_idle(dest_open, None)?;
    let (changes, audit) = status_and_index_audit(dest_open, false, None)?;
    if audit.has_conflicts {
        return Err(format!(
            "destination checkout {} has unresolved conflicts; resolve before merging",
            dest_wd.display()
        ));
    }
    if audit.has_assume_valid {
        return Err(format!(
            "cannot verify destination worktree {} with assume-unchanged index entries",
            dest_wd.display()
        ));
    }
    if !changes.is_empty() {
        return Err(format!(
            "worktree is dirty: {topic} ({}); commit or move changes before merging",
            dest_wd.display()
        ));
    }
    Ok(())
}

/// Merge a task branch cleanly into its recorded destination topic (using either
/// the checked-out destination worktree or a detached integration worktree when
/// the destination branch isn't checked out!), publish via CAS `RefTransaction`,
/// mark the task `merged`, and remove the task checkout if safe.
pub fn merge_task(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    number: usize,
    custom_worktree: Option<&Path>,
    sig_env: &SignatureEnv,
    out: &mut dyn Write,
) -> Result<(), String> {
    let task_lock_path = repo_state_dir(&opened.common_dir).join(format!("task-{number}.lock"));
    let _task_lock = StateLock::try_exclusive(&task_lock_path)
        .map_err(|e| format!("task {number} is locked: {e}"))?;
    merge_task_locked(opened, env, store, number, custom_worktree, sig_env, out)
}

fn merge_task_locked(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    number: usize,
    custom_worktree: Option<&Path>,
    sig_env: &SignatureEnv,
    out: &mut dyn Write,
) -> Result<(), String> {
    let task = store.read(number)?;
    let id = task.id();
    let task_branch = task_branch_name(&id);

    let merge_lock_path = repo_state_dir(&opened.common_dir).join("merge.lock");
    let merge_lock =
        StateLock::acquire_with_timeout(&merge_lock_path, std::time::Duration::from_secs(30))
            .map_err(|e| e.to_string())?;

    let task_ref = reference_exact(opened, &task_branch)
        .map_err(|_| format!("task branch {task_branch} does not exist"))?;
    let task_tip = task_ref
        .id
        .ok_or_else(|| format!("task branch {task_branch} must not be symbolic"))?;

    // Check task worktree is clean & idle if present.
    let wt_found = match custom_worktree {
        Some(p) => Some((task_worktree_name(&id), p.to_path_buf())),
        None => find_task_worktree(opened, env, &id)?,
    };
    if let Some((_, ref wt_path)) = wt_found {
        let wt_open = open_fail_closed(wt_path, env, &OpenHooks::default())?;
        require_idle(&wt_open, None)?;
        let (changes, audit) = status_and_index_audit(&wt_open, false, None)?;
        if audit.has_conflicts || !changes.is_empty() {
            return Err(format!(
                "task checkout {} has uncommitted changes; commit or clean before merging",
                wt_path.display()
            ));
        }
    }

    let topic =
        parse_topic(&task.content)?.unwrap_or_else(|| store.config.default_target_branch.clone());
    let dest_ref = format!("refs/heads/{topic}");
    let dest_tip = reference_exact(opened, &dest_ref)
        .map_err(|_| format!("destination branch {topic:?} does not exist"))?
        .id
        .ok_or_else(|| format!("destination branch {topic:?} must not be symbolic"))?;

    // Locate any primary or linked worktree checked out to `dest_ref`.
    let dest_checkout = find_destination_checkout(opened, env, &dest_ref, &topic)?;

    // Evaluate destination branch config for `merge.verifySignatures` and `merge.ff`.
    // Per ADR-0009, when `dest_ref` is not checked out in any worktree, resolve shared
    // config in `dest_ref`'s branch context and resolve relative verifier/signer paths
    // against `opened.common_dir` rather than the caller's checkout.
    let dest_records = match dest_checkout {
        Some(ref dest_open) => dest_open.effective_records.clone(),
        None => evaluate_branch_config(opened, env, &dest_ref)?,
    };
    let crypto_dir = dest_checkout
        .as_ref()
        .and_then(|d| d.work_dir.as_deref())
        .unwrap_or(opened.common_dir.as_path());
    let sig_policy = parse_signing_policy(&dest_records, env.home.as_deref())?;
    if sig_policy.verify {
        let (sig_bytes, payload_bytes) =
            extract_commit_signature(opened, task_tip).map_err(|_| {
                format!("merge.verifySignatures is enabled, but {id} ({task_tip}) is not signed")
            })?;
        verify_merge_signature(&sig_policy, &payload_bytes, &sig_bytes, crypto_dir, None)?;
    }

    let mut merge_ff = "true".to_string();
    for rec in &dest_records {
        if rec.key == "merge.ff" {
            if let Some(ref v) = rec.value {
                merge_ff = v.to_ascii_lowercase();
            } else {
                merge_ff = "true".to_string();
            }
        }
    }

    let sigs = resolve_signatures_from_records(&dest_records, sig_env)?;

    // Check if already merged (task_tip == dest_tip or ancestor of dest_tip).
    let merge_base_id = opened
        .repo
        .merge_base(dest_tip, task_tip)
        .ok()
        .flatten()
        .map(|mb| mb.detach());
    let already_ancestor = merge_base_id == Some(task_tip);
    let can_ff = merge_base_id == Some(dest_tip);

    // Preflight the destination checkout before preparing a merge or publishing `dest_ref`.
    if !already_ancestor {
        if let Some(ref dest_open) = dest_checkout {
            preflight_destination_checkout(dest_open, &topic)?;
        }
    }

    let new_dest_commit = if already_ancestor {
        dest_tip
    } else if merge_ff == "only" && !can_ff {
        return Err(format!(
            "cannot fast-forward {topic} to {id} with merge.ff=only; rebase or merge {topic} into {id} first"
        ));
    } else if can_ff && merge_ff != "false" && merge_ff != "no" && merge_ff != "0" {
        task_tip
    } else {
        // Perform clean 3-way merge inside a detached integration worktree so we
        // never disturb any user checkout until publication preflight succeeds.
        let int_parent = create_private_temp_dir(&std::env::temp_dir(), "tasks-integrate-")
            .map_err(|e| format!("create integration tempdir: {e}"))?;
        let int_name = int_parent
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("tasks-integrate")
            .to_owned();
        let int_dir = int_parent.join("worktree");
        if let Err(e) = add_detached_worktree_with_committer(
            opened,
            env,
            &int_name,
            &int_dir,
            dest_tip,
            &sigs.committer,
            None,
        ) {
            let _ = fs::remove_dir_all(&int_parent);
            let _ = fs::remove_dir_all(opened.common_dir.join("worktrees").join(&int_name));
            return Err(e);
        }
        let merge_res = (|| -> Result<gix::ObjectId, String> {
            let int_open = open_fail_closed(&int_dir, env, &OpenHooks::default())?;
            let merged_tree = merge_clean_into_index(&int_open, task_tip)
                .map_err(|e| format!("merge {id} into {topic}: {e}"))?;
            let msg = format!(
                "Merge branch '{}' ({id}: {})\n",
                task_branch
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&task_branch),
                task.title
            );
            let payload = commit_buffer(
                opened,
                merged_tree,
                &[dest_tip, task_tip],
                &sigs.author,
                &sigs.committer,
                &msg,
            )?;
            let commit_id = if sig_policy.sign {
                let sig = sign_payload(
                    &sig_policy,
                    &payload,
                    &sigs.committer,
                    crypto_dir,
                    env.home.as_deref(),
                )?;
                write_signed_commit(opened, &payload, &sig)?
            } else {
                let parsed = gix::objs::CommitRef::from_bytes(&payload, opened.repo.object_hash())
                    .map_err(|e| e.to_string())?;
                let owned = gix::objs::Commit::try_from(parsed).map_err(|e| e.to_string())?;
                opened
                    .repo
                    .write_object(owned)
                    .map_err(|e| format!("write merge commit: {e}"))?
                    .detach()
            };
            Ok(commit_id)
        })();
        // Clean up temporary integration worktree.
        let _ = fs::remove_dir_all(&int_parent);
        let _ = fs::remove_dir_all(opened.common_dir.join("worktrees").join(&int_name));
        merge_res?
    };

    if new_dest_commit != dest_tip {
        let mut expected = BTreeMap::new();
        expected.insert(dest_ref.clone(), Some(dest_tip));
        expected.insert(task_branch.clone(), Some(task_tip));
        let tx = RefTransaction::prepare(
            opened,
            Some(&dest_ref),
            Some(new_dest_commit),
            &expected,
            Some(sigs.committer.clone()),
            &format!("merge {id} into {topic}"),
        )
        .map_err(|e| e.to_string())?;

        // Re-locate and preflight the destination checkout under the ref transaction
        // lock, updating its worktree/index BEFORE committing `dest_ref` so any
        // checkout failure leaves `dest_ref` unpublished.
        let current_dest = find_destination_checkout(opened, env, &dest_ref, &topic)?;
        let dest_changed = match (&dest_checkout, &current_dest) {
            (None, None) => false,
            (Some(orig), Some(cur)) => {
                orig.git_dir != cur.git_dir
                    || orig.work_dir != cur.work_dir
                    || read_head(cur).ok().and_then(|h| h.id) != Some(dest_tip)
            }
            _ => true,
        };
        if dest_changed {
            return Err(format!("{topic} checkout changed during merge; retry"));
        }

        if let Some(ref dest_open) = current_dest {
            preflight_destination_checkout(dest_open, &topic)?;
            let old_tree = dest_open
                .repo
                .find_commit(dest_tip)
                .map_err(|e| e.to_string())?
                .tree_id()
                .map_err(|e| e.to_string())?
                .detach();
            let new_tree = dest_open
                .repo
                .find_commit(new_dest_commit)
                .map_err(|e| e.to_string())?
                .tree_id()
                .map_err(|e| e.to_string())?
                .detach();
            crate::sparse_merge::sparse_checkout_trees(dest_open, old_tree, new_tree)
                .map_err(|e| format!("checkout merged destination: {e}"))?;
        }

        tx.commit().map_err(|e| e.to_string())?;
    }

    // Mark task status as `merged` on `refs/heads/tasks`.
    let updated_content = with_status(&task.content, "merged")?;
    let note = format!("Merged into `{topic}` at `{new_dest_commit}`.");
    let final_content = append_note(
        &updated_content,
        "Merged",
        &note,
        &format_utc_rfc3339(now_unix_secs()),
    );
    let rel = store.relative_path(&task);
    store.commit_changes(
        &[(&rel, final_content.as_bytes())],
        &[],
        &format!("chore: merge {id}"),
        sig_env,
    )?;

    // Safely remove task checkout if clean & unlocked.
    if let Some((wt_name, wt_path)) = wt_found {
        if let Ok(wt_open) = open_fail_closed(&wt_path, env, &OpenHooks::default()) {
            if let Ok(wt_head) = read_head(&wt_open) {
                let exp_paths = ExpectedWorktreePaths {
                    git_dir: wt_open.git_dir.clone(),
                    common_dir: wt_open.common_dir.clone(),
                    work_dir: wt_path.clone(),
                };
                let _ = remove_worktree(opened, env, &wt_name, &exp_paths, &wt_head, false);
            }
        }
    }

    // Release merge.lock before running external post-merge hook (ADR-0009).
    drop(merge_lock);
    run_hook_if_present(
        dest_checkout.as_ref().unwrap_or(opened),
        env,
        "post-merge",
        &["0"],
    )?;

    let _ = writeln!(out, "Merged {id} into {topic} ({new_dest_commit})");
    Ok(())
}

/// Spawn a detached background child running `tasks run <numbers...> [opts]`
/// without `--background`, returning the child PID immediately.
pub fn launch_background_run(
    cwd: &Path,
    numbers: &[usize],
    model: Option<&str>,
    prompt: Option<&str>,
    no_merge: bool,
    parallel: bool,
) -> Result<u32, String> {
    let exe = std::env::current_exe().map_err(|e| format!("locate tasks executable: {e}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.current_dir(cwd);
    cmd.arg("run");
    for n in numbers {
        cmd.arg(n.to_string());
    }
    if let Some(m) = model {
        cmd.arg("--model").arg(m);
    }
    if let Some(p) = prompt {
        cmd.arg("--prompt").arg(p);
    }
    if no_merge {
        cmd.arg("--no-merge");
    }
    if parallel {
        cmd.arg("--parallel");
    }
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::null());
    cmd.stderr(std::process::Stdio::null());
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn background task runner: {e}"))?;
    Ok(child.id())
}

/// Run multiple task numbers concurrently by spawning one isolated `tasks run <N>`
/// child process per task (matching Go `main:internal/cli/parallel.go` — avoids
/// multi-threaded `fork()` + `setsid()` deadlocks and streams output live).
#[allow(clippy::too_many_arguments)]
pub fn launch_parallel_runs(
    cwd: &Path,
    _env: &DiscoveryEnv,
    _user_cfg: &UserConfig,
    numbers: &[usize],
    model_opt: Option<&str>,
    prompt_opt: Option<&str>,
    no_merge: bool,
    _sig_env: &SignatureEnv,
    out: &mut dyn Write,
) -> Result<(), String> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};

    let exe = std::env::current_exe().map_err(|e| format!("locate tasks executable: {e}"))?;
    let mut children = Vec::with_capacity(numbers.len());

    for &n in numbers {
        let mut cmd = Command::new(&exe);
        cmd.current_dir(cwd).arg("run").arg(n.to_string());
        if let Some(m) = model_opt {
            cmd.arg("--model").arg(m);
        }
        if let Some(p) = prompt_opt {
            cmd.arg("--prompt").arg(p);
        }
        if no_merge {
            cmd.arg("--no-merge");
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let child = cmd
            .spawn()
            .map_err(|e| format!("spawn parallel worker for task {n}: {e}"))?;
        let _ = writeln!(out, "Started task {n} (pid {})", child.id());
        children.push((n, child));
    }
    let _ = out.flush();

    let out_lock = Arc::new(Mutex::new(()));
    let results: Vec<(usize, Result<(), String>)> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(children.len());
        for (n, mut child) in children {
            let out_lock = Arc::clone(&out_lock);
            handles.push((
                n,
                s.spawn(move || -> Result<(), String> {
                    if let Some(stdout) = child.stdout.take() {
                        let mut reader = BufReader::new(stdout);
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match reader.read_line(&mut line) {
                                Ok(0) => break,
                                Ok(_) => {
                                    let _guard = out_lock.lock();
                                    let trimmed = line.trim_end_matches(['\r', '\n']);
                                    println!("[{n}] {trimmed}");
                                }
                                Err(_) => break,
                            }
                        }
                    }
                    let status = child
                        .wait()
                        .map_err(|e| format!("wait for task {n}: {e}"))?;
                    if status.success() {
                        Ok(())
                    } else {
                        let code = status
                            .code()
                            .or_else(|| status.signal().map(|sig| 128 + sig))
                            .unwrap_or(1);
                        Err(format!("exited with status {code}"))
                    }
                }),
            ));
        }
        handles
            .into_iter()
            .map(|(n, h)| {
                let res = h
                    .join()
                    .unwrap_or_else(|_| Err(format!("worker monitor panicked for task {n}")));
                (n, res)
            })
            .collect()
    });

    let mut failures = Vec::new();
    for (n, res) in results {
        if let Err(e) = res {
            failures.push(format!("task {n}: {e}"));
        }
    }
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    Ok(())
}

/// Interactive `tasks status --watch` loop: clears and redraws status with
/// cumulative elapsed time. `max_ticks` allows deterministic unit/integration testing.
pub fn watch_status_loop(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    poll_interval: std::time::Duration,
    max_ticks: Option<usize>,
) -> Result<(), String> {
    let started = std::time::Instant::now();
    let mut ticks = 0usize;
    loop {
        let opened = open_fail_closed(cwd, env, &OpenHooks::default())?;
        let store = TaskStore::open(&opened, env)?;
        let report = build_status_report(&opened, env, &store)?;
        let elapsed = started.elapsed().as_secs();
        let mins = elapsed / 60;
        let secs = elapsed % 60;

        let _ = write!(out, "\x1b[H\x1b[2J");
        let _ = writeln!(out, "tasks status (watching {mins}m{secs:02}s)");
        if report.merging {
            let _ = writeln!(out, "Merge in progress.");
        }
        if report.tasks.is_empty() {
            let _ = writeln!(out, "No active or blocked tasks.");
        } else {
            for t in &report.tasks {
                let mut line = format!(
                    "{}\t{}\t{}",
                    t.id,
                    t.status,
                    crate::terminal::plain(&t.title)
                );
                if let Some(ref wt) = t.worktree {
                    line.push_str(&format!("\t{}", crate::terminal::plain(wt)));
                }
                if let Some(ref act) = t.activity {
                    line.push_str(&format!("\t{}", crate::terminal::plain(act)));
                }
                let _ = writeln!(out, "{line}");
            }
        }
        let _ = out.flush();

        ticks += 1;
        if let Some(limit) = max_ticks {
            if ticks >= limit {
                break;
            }
        }
        std::thread::sleep(poll_interval);
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSessionRecord {
    pub worktree: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_file: String,
}

fn claim_path(state_dir: &Path, number: usize) -> PathBuf {
    state_dir.join(format!("claim-{number}.json"))
}

pub fn read_task_session(
    state_dir: &Path,
    number: usize,
) -> Result<Option<TaskSessionRecord>, String> {
    let p = claim_path(state_dir, number);
    match read_bounded_regular_file(&p, true, 64 << 10) {
        Ok((bytes, _)) => {
            let rec: TaskSessionRecord = serde_json::from_slice(&bytes)
                .map_err(|e| format!("parse {}: {e}", p.display()))?;
            Ok(Some(rec))
        }
        Err(crate::safe_fs::SafeFsError::NotFound) => Ok(None),
        Err(e) => Err(format!("read {}: {e}", p.display())),
    }
}

/// Resolve Pi's session storage directory matching Go `newSessionDirectory`:
/// `$PI_CODING_AGENT_DIR/sessions/dev.wincent.tasks` (defaulting to
/// `$HOME/.pi/agent/sessions/dev.wincent.tasks`), which `nono`'s Pi sandbox allows.
pub fn pi_sessions_dir(scope: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
    let raw = std::env::var("PI_CODING_AGENT_DIR").unwrap_or_default();
    let agent_dir = if raw.is_empty() || raw == "~" || raw.starts_with("~/") {
        let h = home.ok_or_else(|| "locate Pi session store: HOME is unset".to_string())?;
        if raw.is_empty() {
            h.join(".pi").join("agent")
        } else if raw == "~" {
            h.to_path_buf()
        } else {
            h.join(&raw[2..])
        }
    } else {
        let p = PathBuf::from(&raw);
        if p.is_absolute() { p } else { scope.join(p) }
    };
    Ok(agent_dir.join("sessions").join("dev.wincent.tasks"))
}

fn generate_uuid_v4() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    let mut f = fs::File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(&mut bytes)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// Reuse an existing valid Pi session from `claim-<N>.json`, or initialize a new
/// Pi v3 JSONL session file under `~/.pi/agent/sessions/dev.wincent.tasks/` with
/// `"cwd"` pointing at the canonical task checkout.
pub fn prepare_pi_session(
    state_dir: &Path,
    scope: &Path,
    wt_path: &Path,
    branch: &str,
    number: usize,
    home: Option<&Path>,
) -> Result<TaskSessionRecord, String> {
    let canonical_wt = fs::canonicalize(wt_path).unwrap_or_else(|_| wt_path.to_path_buf());
    let wt_str = canonical_wt.to_string_lossy().into_owned();

    if let Some(saved) = read_task_session(state_dir, number)? {
        if saved.worktree == wt_str && !saved.session_file.is_empty() {
            let sp = Path::new(&saved.session_file);
            if sp.is_file() {
                return Ok(saved);
            }
        }
    }

    let sessions_dir = pi_sessions_dir(scope, home)?;
    fs::create_dir_all(&sessions_dir)
        .map_err(|e| format!("create Pi sessions dir {}: {e}", sessions_dir.display()))?;
    let id = generate_uuid_v4()?;
    let session_file = sessions_dir.join(format!("{id}.jsonl"));
    let header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": id,
        "cwd": wt_str,
        "timestamp": format_utc_rfc3339(now_unix_secs()),
    });
    let mut line = serde_json::to_string(&header).map_err(|e| e.to_string())?;
    line.push('\n');
    atomic_write(&session_file, line.as_bytes())?;

    let record = TaskSessionRecord {
        worktree: wt_str,
        branch: branch.to_owned(),
        session_id: Some(id),
        session_file: session_file.to_string_lossy().into_owned(),
    };
    let mut rec_bytes = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
    rec_bytes.push(b'\n');
    atomic_write(&claim_path(state_dir, number), &rec_bytes)?;
    Ok(record)
}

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

struct PiJsonProgress {
    summary: String,
    failure: String,
}

impl PiJsonProgress {
    fn handle_line(&mut self, line: &str, out: &mut dyn Write) {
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
        let msg = match kind {
            "tool_execution_start" => {
                let name = val
                    .get("toolName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool");
                Some(format!("Running {}...", crate::terminal::plain(name)))
            }
            "tool_execution_end" => {
                if val
                    .get("isError")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    let name = val
                        .get("toolName")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool");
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
                let text = parts.join("\n").trim().to_owned();
                self.summary = text.clone();
                if text.is_empty() {
                    None
                } else {
                    Some(crate::terminal::plain(&text))
                }
            }
            _ => None,
        };
        if let Some(text) = msg {
            let _ = writeln!(out, "{text}");
            let _ = out.flush();
        }
    }
}

/// Launch Pi (interactive or non-interactive) for a task checkout.
#[allow(clippy::too_many_arguments)]
pub fn launch_pi(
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
    out: &mut dyn Write,
) -> Result<(), String> {
    let state_dir = repo_state_dir(&opened.common_dir);
    let task_lock_path = state_dir.join(format!("task-{number}.lock"));
    let _task_lock = StateLock::try_exclusive(&task_lock_path)
        .map_err(|e| format!("task {number} is locked: {e}"))?;
    let task = store.read(number)?;
    let id = task.id();
    let topic =
        parse_topic(&task.content)?.unwrap_or_else(|| store.config.default_target_branch.clone());
    let wt_path = ensure_task_worktree(opened, env, store, &task, custom_worktree, sig_env)?;
    let branch = task_branch_name(&id);

    // Launch Pi from the repository container (`parent(common_dir)`) so sandboxes
    // like `nono` grant access to `.git/`, `AGENTS.md`, and the task worktree,
    // while the Pi session header sets Pi's working directory to `wt_path`!
    let repo_container = opened
        .common_dir
        .parent()
        .unwrap_or(opened.common_dir.as_path());
    let scope = fs::canonicalize(repo_container).unwrap_or_else(|_| repo_container.to_path_buf());
    let session = prepare_pi_session(
        &state_dir,
        &scope,
        &wt_path,
        &branch,
        number,
        env.home.as_deref(),
    )?;

    // Mark active if open or blocked.
    if matches!(task.status.as_str(), "open" | "blocked") {
        let updated = with_status(&task.content, "active")?;
        let rel = store.relative_path(&task);
        store.commit_changes(
            &[(&rel, updated.as_bytes())],
            &[],
            &format!("chore: activate {id}"),
            sig_env,
        )?;
    }

    let mut args = vec![
        "pi".to_string(),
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

    eprintln!(
        "{id}: {}\nTopic: {topic}\nCheckout: {}\nSession: {}",
        crate::terminal::plain(&task.title),
        wt_path.display(),
        session.session_file
    );

    if interactive {
        let code = run_interactive(&args, Some(&scope), &extra_env)?;
        if code != 0 {
            return Err(format!("pi exited with status {code} for {id}"));
        }
        return Ok(());
    }

    // Non-interactive `tasks run`: match Go `main` (`stdin = /dev/null`,
    // `stdout = pipe` parsed as JSON events, `stderr = inherit`, `setsid = true`).
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .current_dir(&scope)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    for (k, v) in &extra_env {
        cmd.env(k, v);
    }
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn pi for {id}: {e}"))?;
    let mut progress = PiJsonProgress {
        summary: String::new(),
        failure: String::new(),
    };
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => progress.handle_line(line.trim_end_matches(['\r', '\n']), out),
                Err(_) => break,
            }
        }
    }
    let status = child
        .wait()
        .map_err(|e| format!("wait for pi on {id}: {e}"))?;
    let code = status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1);
    let needs_attn = progress
        .summary
        .get(..16)
        .is_some_and(|p| p.eq_ignore_ascii_case("Needs attention:"));

    if code != 0 || !progress.failure.is_empty() || needs_attn {
        if let Ok(fresh) = store.read(number) {
            if let Ok(blocked) = with_status(&fresh.content, "blocked") {
                let rel = store.relative_path(&fresh);
                let _ = store.commit_changes(
                    &[(&rel, blocked.as_bytes())],
                    &[],
                    &format!("chore: record blocked for {id}"),
                    sig_env,
                );
            }
        }
        let reason = if !progress.failure.is_empty() {
            progress.failure
        } else if needs_attn {
            progress.summary
        } else {
            format!("pi exited with status {code} for {id}")
        };
        return Err(format!(
            "{id} needs attention: {reason}\nCheckout: {}; session: {}\nContinue with `tasks run {number}`",
            wt_path.display(),
            session.session_file
        ));
    }

    if no_merge {
        let fresh = store.read(number)?;
        let done = with_status(&fresh.content, "done")?;
        let rel = store.relative_path(&fresh);
        store.commit_changes(
            &[(&rel, done.as_bytes())],
            &[],
            &format!("chore: record done for {id}"),
            sig_env,
        )?;
        let _ = writeln!(
            out,
            "{id} ready for review\nCheckout: {}; session: {}",
            wt_path.display(),
            session.session_file
        );
        return Ok(());
    }

    merge_task_locked(opened, env, store, number, Some(&wt_path), sig_env, out)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Status report & Cleanup preview/apply
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct StatusReport {
    pub tasks: Vec<StatusTaskEntry>,
    pub merging: bool,
}

#[derive(Debug, Serialize)]
pub struct StatusTaskEntry {
    pub id: String,
    pub number: usize,
    pub status: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
}

const MAX_SESSION_HEADER_BYTES: u64 = 64 << 10;

fn read_session_activity(
    session_path: &Path,
    expected_worktree: &Path,
    expected_session_id: Option<&str>,
) -> Option<String> {
    let (file, _) = open_regular_file(session_path, true).ok()?;
    let mut reader = BufReader::new(file);
    let mut header_line = Vec::new();
    let n = reader
        .by_ref()
        .take(MAX_SESSION_HEADER_BYTES)
        .read_until(b'\n', &mut header_line)
        .ok()?;
    if n == 0 {
        return None;
    }
    validate_header(&header_line, expected_worktree, expected_session_id).ok()?;
    reader.seek(SeekFrom::Start(0)).ok()?;
    let file = reader.into_inner();
    ActivityTracker::new(file, session_path.to_path_buf())
        .ok()
        .and_then(|mut tr| tr.poll(now_unix_secs()).ok().flatten())
        .map(|a| a.description)
}

pub fn build_status_report(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
) -> Result<StatusReport, String> {
    let tasks = store.scan(false, false)?;
    let state_dir = repo_state_dir(&opened.common_dir);
    let sessions_dir = state_dir.join("sessions");
    let merge_lock_path = state_dir.join("merge.lock");
    let merging = matches!(
        StateLock::try_exclusive(&merge_lock_path),
        Err(crate::state::LockError::Busy)
    );

    let mut items = Vec::new();
    for t in tasks {
        if !matches!(t.status.as_str(), "active" | "blocked" | "done") {
            continue;
        }
        let id = t.id();
        let wt_path = find_task_worktree(opened, env, &id)?.map(|(_, p)| p);
        let wt = wt_path
            .as_deref()
            .map(|p| abbreviate_home(p, env.home.as_deref()));
        let saved = read_task_session(&state_dir, t.number).ok().flatten();
        let (session_path, expected_id, expected_wt) = match saved {
            Some(rec) if !rec.session_file.is_empty() => {
                let expected_wt = wt_path
                    .clone()
                    .or_else(|| (!rec.worktree.is_empty()).then(|| PathBuf::from(rec.worktree)))
                    .unwrap_or_else(|| default_task_worktree_dir(opened, &id));
                (PathBuf::from(rec.session_file), rec.session_id, expected_wt)
            }
            _ => (
                sessions_dir.join(format!("{}.jsonl", id.to_ascii_lowercase())),
                None,
                wt_path
                    .clone()
                    .unwrap_or_else(|| default_task_worktree_dir(opened, &id)),
            ),
        };
        let activity = read_session_activity(&session_path, &expected_wt, expected_id.as_deref());
        items.push(StatusTaskEntry {
            id,
            number: t.number,
            status: t.status,
            title: t.title,
            worktree: wt,
            activity,
        });
    }
    Ok(StatusReport {
        tasks: items,
        merging,
    })
}

pub fn abbreviate_home(path: &Path, home: Option<&Path>) -> String {
    if let Some(h) = home {
        if let Ok(rel) = path.strip_prefix(h) {
            return format!("~/{}", rel.display());
        }
    }
    path.display().to_string()
}

#[derive(Debug)]
pub struct CleanupCandidate {
    pub id: String,
    pub number: usize,
    pub branch: String,
    pub tip: gix::ObjectId,
    pub worktree: Option<(String, PathBuf)>,
    pub topic: String,
    pub dest_ref: String,
    pub dest_tip: gix::ObjectId,
}

fn is_tip_integrated(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    tip: gix::ObjectId,
    dest_tip: gix::ObjectId,
    dest_ref: &str,
) -> Result<bool, String> {
    if dest_tip == tip {
        return Ok(true);
    }
    match opened.repo.merge_base(dest_tip, tip) {
        Ok(Some(mb)) if mb.detach() == tip => return Ok(true),
        Ok(Some(_)) => {}
        Ok(None) => return Ok(false),
        Err(e) => return Err(format!("check merge base for {dest_ref}: {e}")),
    }
    merge_would_keep_tree(opened, env, tip, dest_tip, dest_ref, false)
}

pub fn find_cleanup_candidates(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
    filter_number: Option<usize>,
) -> Result<Vec<CleanupCandidate>, String> {
    let protected_topics = store.committed_topics()?;
    let refs = references_with_prefix(opened, "refs/heads/task/")?;
    let mut out = Vec::new();

    for (ref_name, target) in refs {
        let Some(tip) = target.id else { continue };
        let branch_short = ref_name.strip_prefix("refs/heads/").unwrap_or(&ref_name);
        // ADR-0009: Never delete a task branch recorded as another task's `Topic:` destination!
        if protected_topics.contains_key(branch_short) {
            continue;
        }
        let short = ref_name
            .strip_prefix("refs/heads/task/")
            .unwrap_or(&ref_name);
        let Ok((pref_opt, num)) = parse_number(short) else {
            continue;
        };
        if let Some(pref) = pref_opt {
            if pref != store.config.prefix {
                continue;
            }
        }
        if let Some(want) = filter_number {
            if num != want {
                continue;
            }
        }
        let id = format_id(&store.config.prefix, num);
        let topic = match store.read(num) {
            Ok(t) => parse_topic(&t.content)?
                .unwrap_or_else(|| store.config.default_target_branch.clone()),
            Err(_) => store.config.default_target_branch.clone(),
        };
        let dest_ref = format!("refs/heads/{topic}");
        let Ok(dest) = reference_exact(opened, &dest_ref) else {
            continue;
        };
        let Some(dest_tip) = dest.id else { continue };

        if is_tip_integrated(opened, env, tip, dest_tip, &dest_ref)? {
            let wt = find_task_worktree(opened, env, &id)?;
            out.push(CleanupCandidate {
                id,
                number: num,
                branch: ref_name,
                tip,
                worktree: wt,
                topic,
                dest_ref,
                dest_tip,
            });
        }
    }
    Ok(out)
}

pub fn apply_cleanup(
    cwd: &Path,
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    candidates: &[CleanupCandidate],
    sig_env: &SignatureEnv,
    out: &mut dyn Write,
) -> Result<(), String> {
    let cwd_canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for c in candidates {
        if let Some((_, ref wt_path)) = c.worktree {
            let wt_canon = fs::canonicalize(wt_path).unwrap_or_else(|_| wt_path.clone());
            if cwd_canon.starts_with(&wt_canon) {
                return Err(format!(
                    "cannot remove worktree {} while running from inside it",
                    wt_path.display()
                ));
            }
        }
    }
    let merge_lock_path = repo_state_dir(&opened.common_dir).join("merge.lock");
    let _merge_lock =
        StateLock::acquire_with_timeout(&merge_lock_path, std::time::Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
    let sigs = resolve_signatures_from_records(&opened.effective_records, sig_env)?;

    for c in candidates {
        let task_lock_path =
            repo_state_dir(&opened.common_dir).join(format!("task-{}.lock", c.number));
        let _task_lock = StateLock::try_exclusive(&task_lock_path)
            .map_err(|e| format!("task {} is locked: {e}", c.id))?;

        // Re-read BOTH branch and destination fresh under lock and re-verify integration
        // so commits pushed between preview and `--apply` are NEVER deleted!
        let Ok(cur_ref) = reference_exact(opened, &c.branch) else {
            continue;
        };
        let Some(cur_id) = cur_ref.id else {
            return Err(format!(
                "branch {} became symbolic; refusing cleanup",
                c.branch
            ));
        };
        let dest = reference_exact(opened, &c.dest_ref).map_err(|_| {
            format!(
                "destination branch {} disappeared before cleanup",
                c.dest_ref
            )
        })?;
        let Some(cur_dest_tip) = dest.id else {
            return Err(format!(
                "destination branch {} became symbolic; refusing cleanup",
                c.dest_ref
            ));
        };
        if !is_tip_integrated(opened, env, cur_id, cur_dest_tip, &c.dest_ref)? {
            return Err(format!(
                "branch {} changed ({cur_id}) and is no longer integrated into {}; refusing cleanup",
                c.branch, c.dest_ref
            ));
        }

        if let Some((ref wt_name, ref wt_path)) = c.worktree {
            let wt_open = open_fail_closed(wt_path, env, &OpenHooks::default())?;
            let wt_head = read_head(&wt_open)?;
            let exp_paths = ExpectedWorktreePaths {
                git_dir: wt_open.git_dir.clone(),
                common_dir: wt_open.common_dir.clone(),
                work_dir: wt_path.clone(),
            };
            remove_worktree(opened, env, wt_name, &exp_paths, &wt_head, true)?;
            let _ = writeln!(out, "Removed worktree {}", wt_path.display());
        }

        // Pin BOTH `c.branch` and `c.dest_ref` in `RefTransaction` so neither can move during delete!
        let mut expected = BTreeMap::new();
        expected.insert(c.branch.clone(), Some(cur_id));
        expected.insert(c.dest_ref.clone(), Some(cur_dest_tip));
        let tx = RefTransaction::prepare(
            opened,
            Some(&c.branch),
            None,
            &expected,
            Some(sigs.committer.clone()),
            &format!("cleanup merged branch {}", c.id),
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        let _ = writeln!(out, "Removed branch {}", c.branch);
    }
    Ok(())
}

/// Suppress unused warnings for ActorSignature if not referenced directly.
#[allow(dead_code)]
fn _keep_sig(_: &ActorSignature) {}
