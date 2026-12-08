use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use crate::discovery::{
    DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed, parse_git_bool,
};
use crate::inspect::{
    ExpectedWorktreePaths, HeadInfo, IndexAudit, STATUS_INDEX_DELETED, STATUS_INDEX_MODIFIED,
    STATUS_INDEX_NEW, STATUS_INDEX_TYPECHANGE, describe_changes, index_matches_commit, read_head,
    reference_exact, remove_worktree, remove_worktree_with_cwd, require_idle,
    status_and_index_audit, write_index_tree,
};
use crate::process::signal_name;
use crate::safe_fs::{SafeFsError, create_private_temp_dir, read_bounded_regular_file};
use crate::signing::{parse_signing_policy, sign_payload, verify_merge_signature};
use crate::sparse_merge::{SparseMergeError, merge_clean_into_index, sparse_checkout_trees};
use crate::state::{LockError, StateLock, atomic_write, repo_state_dir};
use crate::store::{BRANCH as STORE_BRANCH, Task, TaskStore, resolve_task_destination};
use crate::terminal::{self, Presentation};
use crate::transactions::{
    RefTransaction, SignatureEnv, commit_buffer, evaluate_branch_config, extract_commit_signature,
    resolve_signatures_from_records, write_signed_commit,
};
use crate::worktrees::{
    add_detached_worktree_with_committer, list_worktrees, primary_worktree_path,
};

use super::WorkflowError;
use super::hooks::run_hook_if_present_streaming;
use super::sessions::{
    TaskSessionRecord, acquire_task_lock, read_task_session, write_task_session,
};
use super::worktrees::{
    TaskCheckout, checkout_use_lock_path, find_checkout, is_ancestor, retained_task_branch,
};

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

const STAGED_ONLY_MASK: u32 =
    STATUS_INDEX_NEW | STATUS_INDEX_MODIFIED | STATUS_INDEX_DELETED | STATUS_INDEX_TYPECHANGE;

pub(super) fn short_result(s: &str) -> String {
    let cleaned = terminal::plain(s.trim());
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() > 1200 {
        let mut prefix: String = chars[..1200].iter().collect();
        prefix.push_str("\n(See the session for the rest.)");
        prefix
    } else {
        cleaned
    }
}

pub(super) fn resolve_destination_tip(
    opened: &OpenedRepository,
    topic: &str,
    default_target: &str,
) -> Result<gix::ObjectId, String> {
    let dest_ref = format!("refs/heads/{topic}");
    match reference_exact(opened, &dest_ref) {
        Ok(target) => target
            .id
            .ok_or_else(|| format!("local {topic} is a symbolic ref")),
        Err(err) => {
            if err.contains("casing mismatch") {
                Err(format!(
                    "local branch {topic:?} changed or does not match the exact branch name"
                ))
            } else if topic != default_target {
                Err(format!(
                    "recorded topic {topic:?} is missing; restore it before continuing: {err}"
                ))
            } else {
                Err(format!("read local {topic}: {err}"))
            }
        }
    }
}

fn require_inspectable_index(audit: &IndexAudit) -> Result<(), String> {
    if audit.has_assume_valid {
        let path = audit.assume_valid_path.as_deref().unwrap_or("");
        return Err(format!(
            "cannot verify worktree with assume-unchanged index entry {path:?}"
        ));
    }
    Ok(())
}

pub(super) fn require_clean_worktree(opened: &OpenedRepository) -> Result<IndexAudit, String> {
    let (changes, audit) = status_and_index_audit(opened, false, None)?;
    if audit.has_conflicts || !changes.is_empty() {
        let wd = opened.work_dir.as_deref().unwrap_or(&opened.git_dir);
        return Err(format!(
            "worktree is dirty: {}; commit or move changes before merging",
            wd.display()
        ));
    }
    require_idle(opened, None)?;
    require_inspectable_index(&audit)?;
    Ok(audit)
}

fn unchanged_source(source: &TaskCheckout, env: &DiscoveryEnv) -> Result<(), String> {
    let wt_open = open_fail_closed(&source.work_dir, env, &OpenHooks::default())?;
    let got_git = fs::canonicalize(&wt_open.git_dir).unwrap_or_else(|_| wt_open.git_dir.clone());
    let exp_git = fs::canonicalize(&source.git_dir).unwrap_or_else(|_| source.git_dir.clone());
    let got_common =
        fs::canonicalize(&wt_open.common_dir).unwrap_or_else(|_| wt_open.common_dir.clone());
    let exp_common =
        fs::canonicalize(&source.common_dir).unwrap_or_else(|_| source.common_dir.clone());
    if got_git != exp_git || got_common != exp_common {
        return Err("checkout identity changed; retry".to_string());
    }
    let head = read_head(&wt_open)?;
    if head != source.head {
        return Err("task branch changed during merge; retry".to_string());
    }
    require_clean_worktree(&wt_open)?;
    Ok(())
}

/// Inspect a destination checkout: reject mid-operation markers,
/// `assume-unchanged` entries, conflicts, and any unstaged/untracked/unreadable
/// changes; allow staged-only changes so crash-recovery `index_matches_commit`
/// can verify them under the publication lock (matching Go `destinationChanges`).
fn destination_changes(dest_open: &OpenedRepository, topic: &str) -> Result<bool, String> {
    require_idle(dest_open, None)?;
    let (changes, audit) = status_and_index_audit(dest_open, false, None)?;
    require_inspectable_index(&audit)?;
    if audit.has_conflicts {
        return Err(format!(
            "worktree is dirty: {topic}; commit or move changes before merging ({})",
            describe_changes(&changes)
        ));
    }
    for change in &changes {
        if change.status & !STAGED_ONLY_MASK != 0 {
            return Err(format!(
                "worktree is dirty: {topic}; commit or move changes before merging ({})",
                describe_changes(&changes)
            ));
        }
    }
    Ok(!changes.is_empty())
}

enum PublishMergeError {
    Conflict { where_str: String },
    Other(String),
}

impl From<String> for PublishMergeError {
    fn from(msg: String) -> Self {
        Self::Other(msg)
    }
}

fn cleanup_merge_operation_files(opened: &OpenedRepository) -> Result<(), String> {
    for name in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
        let path = opened.git_dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove {name}: {e}")),
        }
    }
    Ok(())
}

fn cleanup_aborted_merge(
    int_open: &OpenedRepository,
    expected_head: &HeadInfo,
    source_tip: gix::ObjectId,
    merged_tree: gix::ObjectId,
    base_commit: gix::ObjectId,
) {
    let Ok(head) = read_head(int_open) else {
        return;
    };
    if &head != expected_head {
        return;
    }
    if require_idle(int_open, Some("MERGE_HEAD")).is_err() {
        return;
    }
    let merge_head_path = int_open.git_dir.join("MERGE_HEAD");
    match read_bounded_regular_file(&merge_head_path, true, 1024) {
        Ok((bytes, _)) => {
            if gix::ObjectId::from_hex(bytes.trim_ascii()).ok() != Some(source_tip) {
                return;
            }
        }
        Err(SafeFsError::NotFound) => {}
        Err(_) => return,
    }
    let Ok((changes, audit)) = status_and_index_audit(int_open, true, None) else {
        return;
    };
    if audit.has_assume_valid || audit.has_skip_worktree || audit.has_gitlink || audit.has_conflicts
    {
        return;
    }
    for change in &changes {
        if change.status & !STAGED_ONLY_MASK != 0 {
            return;
        }
    }
    let Ok(current_tree) = write_index_tree(int_open) else {
        return;
    };
    if current_tree != merged_tree {
        return;
    }
    let Ok(base_tree) = int_open
        .repo
        .find_commit(base_commit)
        .ok()
        .and_then(|c| c.tree_id().ok())
        .map(|id| id.detach())
        .ok_or(())
    else {
        return;
    };
    if sparse_checkout_trees(int_open, merged_tree, base_tree).is_err() {
        return;
    }
    let _ = cleanup_merge_operation_files(int_open);
}

#[allow(clippy::too_many_arguments)]
fn build_merge_commit(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    dest_records: &[crate::discovery::ConfigRecord],
    crypto_dir: &Path,
    sig_policy: &crate::signing::SigningPolicy,
    source_where: &str,
    source_tip: gix::ObjectId,
    dest_tip: gix::ObjectId,
    task_id: &str,
    task_title: &str,
    sig_env: &SignatureEnv,
    err: &mut dyn Write,
    err_pres: Presentation,
) -> Result<gix::ObjectId, PublishMergeError> {
    let initial_sigs = resolve_signatures_from_records(dest_records, sig_env)?;
    let int_parent = create_private_temp_dir(&std::env::temp_dir(), "tasks-integrate-")
        .map_err(|e| PublishMergeError::Other(format!("create integration tempdir: {e}")))?;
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
        &initial_sigs.committer,
        None,
    ) {
        let _ = fs::remove_dir_all(&int_parent);
        let _ = fs::remove_dir_all(opened.common_dir.join("worktrees").join(&int_name));
        return Err(PublishMergeError::Other(e));
    }

    let expected_paths = ExpectedWorktreePaths {
        git_dir: opened.common_dir.join("worktrees").join(&int_name),
        common_dir: opened.common_dir.clone(),
        work_dir: int_dir.clone(),
    };
    let mut expected_head = HeadInfo {
        branch: None,
        id: Some(dest_tip),
        unborn: false,
    };
    let mut merged_tree: Option<gix::ObjectId> = None;
    let mut committed = false;
    let mut opened_int: Option<OpenedRepository> = None;

    let merge_res = (|| -> Result<gix::ObjectId, PublishMergeError> {
        let int_open = open_fail_closed(&int_dir, env, &OpenHooks::default())?;
        opened_int = Some(int_open);
        let int_open = opened_int.as_ref().unwrap();

        if let Err(e) = merge_clean_into_index(int_open, source_tip) {
            return match e {
                SparseMergeError::Conflict => Err(PublishMergeError::Conflict {
                    where_str: source_where.to_owned(),
                }),
                other => Err(PublishMergeError::Other(other.to_string())),
            };
        }
        merged_tree = Some(write_index_tree(int_open)?);

        // Run `pre-merge-commit` hook before writing `MERGE_MSG`.
        run_hook_if_present_streaming(int_open, env, "pre-merge-commit", &[], err)?;

        // Write `MERGE_MSG` with `Merge <ID>: <title>\n` (Go `internal/cli/merge.go:353`).
        let msg_path = int_open.git_dir.join("MERGE_MSG");
        let initial_msg = format!("Merge {task_id}: {task_title}\n");
        atomic_write(&msg_path, initial_msg.as_bytes())?;
        let msg_path_str = msg_path.to_string_lossy().into_owned();

        // Run `prepare-commit-msg <MERGE_MSG> merge` and `commit-msg <MERGE_MSG>`.
        run_hook_if_present_streaming(
            int_open,
            env,
            "prepare-commit-msg",
            &[&msg_path_str, "merge"],
            err,
        )?;
        run_hook_if_present_streaming(int_open, env, "commit-msg", &[&msg_path_str], err)?;

        // Re-read `MERGE_MSG` fail-closed (regular file, no symlinks/FIFOs) and
        // re-read the on-disk index tree in case hooks edited either.
        let (msg_bytes, _) = read_bounded_regular_file(&msg_path, true, 16 << 20)
            .map_err(|e| PublishMergeError::Other(format!("read MERGE_MSG: {e}")))?;
        let msg = String::from_utf8(msg_bytes)
            .map_err(|_| PublishMergeError::Other("MERGE_MSG must be valid UTF-8".to_string()))?;
        let tree_id = write_index_tree(int_open)?;
        let sigs = resolve_signatures_from_records(dest_records, sig_env)?;
        let payload = commit_buffer(
            opened,
            tree_id,
            &[dest_tip, source_tip],
            &sigs.author,
            &sigs.committer,
            &msg,
        )?;
        let commit_id = if sig_policy.sign {
            let sig = sign_payload(
                sig_policy,
                &payload,
                &sigs.committer,
                crypto_dir,
                env.home.as_deref(),
            )?;
            write_signed_commit(opened, &payload, &sig)?
        } else {
            let parsed = gix::objs::CommitRef::from_bytes(&payload, opened.repo.object_hash())
                .map_err(|e| PublishMergeError::Other(e.to_string()))?;
            let owned = gix::objs::Commit::try_from(parsed)
                .map_err(|e| PublishMergeError::Other(e.to_string()))?;
            opened
                .repo
                .write_object(owned)
                .map_err(|e| PublishMergeError::Other(format!("write merge commit: {e}")))?
                .detach()
        };

        // Update detached `HEAD` of the temporary integration worktree to the new
        // merge commit, clean up merge state, and verify cleanliness before
        // publishing so hook-created untracked/unstaged files block publication.
        let mut head_expected = BTreeMap::new();
        head_expected.insert("HEAD".to_string(), Some(dest_tip));
        let tx = RefTransaction::prepare(
            int_open,
            Some("HEAD"),
            Some(commit_id),
            &head_expected,
            Some(sigs.committer.clone()),
            "prepare task merge",
        )
        .map_err(|e| PublishMergeError::Other(e.to_string()))?;
        tx.commit()
            .map_err(|e| PublishMergeError::Other(e.to_string()))?;
        expected_head.id = Some(commit_id);
        committed = true;

        cleanup_merge_operation_files(int_open)?;
        require_clean_worktree(int_open)?;
        Ok(commit_id)
    })();

    if let (Some(int_open), Some(mt)) = (opened_int.as_ref(), merged_tree) {
        if !committed {
            cleanup_aborted_merge(int_open, &expected_head, source_tip, mt, dest_tip);
        }
    }
    drop(opened_int);

    // Safely remove temporary integration worktree; keep it if hooks left
    // untracked/unstaged/ignored files or unexpected state.
    if let Err(e) = remove_worktree(
        opened,
        env,
        &int_name,
        &expected_paths,
        &expected_head,
        false,
    ) {
        let _ = writeln!(
            err,
            "Kept temporary merge checkout {}: {}",
            err_pres.inline(&int_dir.display().to_string()),
            err_pres.text(&e),
        );
    } else {
        let _ = fs::remove_dir(&int_parent);
    }
    merge_res
}

#[allow(clippy::too_many_arguments)]
fn publish_merge(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    source: Option<&TaskCheckout>,
    source_branch: &str,
    source_tip: gix::ObjectId,
    task: &Task,
    topic: &str,
    dest_tip: gix::ObjectId,
    sig_env: &SignatureEnv,
    err: &mut dyn Write,
    err_pres: Presentation,
) -> Result<(), PublishMergeError> {
    let id = task.id();
    let dest_ref = format!("refs/heads/{topic}");

    if let Some(src) = source {
        unchanged_source(src, env)?;
    }

    let dest_checkout = find_destination_checkout(opened, env, &dest_ref, topic)?;
    if let Some(ref dest_open) = dest_checkout {
        let _ = destination_changes(dest_open, topic)?;
    }

    let can_ff = is_ancestor(opened, dest_tip, source_tip)?;

    // Evaluate destination branch config for `merge.ff` and `merge.verifySignatures`.
    // Per ADR-0009, when `dest_ref` is not checked out in any worktree, resolve shared
    // config in `dest_ref`'s branch context and resolve relative verifier/signer paths
    // against `opened.common_dir` rather than the caller's checkout.
    let dest_records = match dest_checkout {
        Some(ref dest_open) => dest_open.effective_records.clone(),
        None => evaluate_branch_config(opened, env, &dest_ref)?,
    };

    let mut ff = can_ff;
    for rec in dest_records.iter().rev() {
        if rec.key != "merge.ff" {
            continue;
        }
        if rec
            .value
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("only"))
        {
            if !ff {
                return Err(PublishMergeError::Other(format!(
                    "merge.ff=only: merge local {topic} into the task branch, then retry"
                )));
            }
        } else {
            let allowed = parse_git_bool(rec.value.as_deref())
                .map_err(|e| PublishMergeError::Other(format!("merge.ff: {e}")))?;
            ff = ff && allowed;
        }
        break;
    }

    let crypto_dir = dest_checkout
        .as_ref()
        .and_then(|d| d.work_dir.as_deref())
        .unwrap_or(opened.common_dir.as_path());
    let sig_policy = parse_signing_policy(&dest_records, env.home.as_deref())?;
    if sig_policy.verify {
        let (sig_bytes, payload_bytes) =
            extract_commit_signature(opened, source_tip).map_err(|_| {
                PublishMergeError::Other(format!(
                    "verify incoming commit signature: merge.verifySignatures is enabled, but {id} ({source_tip}) is not signed"
                ))
            })?;
        verify_merge_signature(
            &sig_policy,
            &payload_bytes,
            &sig_bytes,
            crypto_dir,
            Some(&mut *err),
        )
        .map_err(|e| PublishMergeError::Other(format!("verify incoming commit signature: {e}")))?;
    }

    let merged = if ff {
        source_tip
    } else {
        let where_str = source
            .map(|s| s.work_dir.display().to_string())
            .unwrap_or_else(|| "the task branch".to_string());
        build_merge_commit(
            opened,
            env,
            &dest_records,
            crypto_dir,
            &sig_policy,
            &where_str,
            source_tip,
            dest_tip,
            &id,
            &task.title,
            sig_env,
            err,
            err_pres,
        )?
    };

    let sigs = resolve_signatures_from_records(&dest_records, sig_env)?;

    // Hooks and validators can take time or touch `tasks/`. Confirm and pin
    // clean metadata on `refs/heads/tasks` BEFORE publishing `dest_ref`.
    let metadata_head = store.confirm_merge_destination(task.number, topic)?;

    let mut expected = BTreeMap::new();
    expected.insert(dest_ref.clone(), Some(dest_tip));
    expected.insert(source_branch.to_owned(), Some(source_tip));
    expected.insert(STORE_BRANCH.to_string(), Some(metadata_head));
    let tx = RefTransaction::prepare(
        opened,
        Some(&dest_ref),
        Some(merged),
        &expected,
        Some(sigs.committer),
        "task merge",
    )
    .map_err(|e| PublishMergeError::Other(e.to_string()))?;

    if let Some(src) = source {
        unchanged_source(src, env)?;
    }

    // Re-locate and preflight the destination checkout under the ref transaction
    // lock, updating its worktree/index BEFORE committing `dest_ref` so any
    // checkout failure leaves `dest_ref` unpublished.
    let current_dest = find_destination_checkout(opened, env, &dest_ref, topic)?;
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
        return Err(PublishMergeError::Other(format!(
            "{topic} checkout changed during merge; retry"
        )));
    }

    if let Some(ref dest_open) = current_dest {
        let staged = destination_changes(dest_open, topic)?;
        if staged {
            // A previous process may have updated the index and worktree but
            // stopped before publishing the ref. Finish only if the index tree
            // already matches the exact merge result; never reset unrelated changes.
            if !index_matches_commit(dest_open, merged)? {
                return Err(PublishMergeError::Other(format!(
                    "worktree is dirty: {topic} has unrelated staged changes; commit or move them before merging"
                )));
            }
        } else {
            let old_tree = dest_open
                .repo
                .find_commit(dest_tip)
                .map_err(|e| PublishMergeError::Other(e.to_string()))?
                .tree_id()
                .map_err(|e| PublishMergeError::Other(e.to_string()))?
                .detach();
            let new_tree = dest_open
                .repo
                .find_commit(merged)
                .map_err(|e| PublishMergeError::Other(e.to_string()))?
                .tree_id()
                .map_err(|e| PublishMergeError::Other(e.to_string()))?
                .detach();
            crate::sparse_merge::sparse_checkout_trees(dest_open, old_tree, new_tree).map_err(
                |e| PublishMergeError::Other(format!("checkout merged destination: {e}")),
            )?;
        }
    }

    tx.commit().map_err(|e| {
        PublishMergeError::Other(format!(
            "could not publish {topic}; inspect its checkout and ref before retrying: {e}"
        ))
    })?;

    // Run `post-merge` ONLY when a merge was published AND a destination
    // checkout exists (never fall back to caller/task worktree). Failure is a
    // warning only — the merge is already published.
    if let Some(ref dest_open) = current_dest {
        if let Err(hook_err) =
            run_hook_if_present_streaming(dest_open, env, "post-merge", &["0"], err)
        {
            let _ = writeln!(
                err,
                "Local {} was updated, but post-merge failed: {}",
                err_pres.inline(topic),
                err_pres.text(&hook_err),
            );
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn auto_remove_merged_checkout(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    cwd: &Path,
    state_dir: &Path,
    number: usize,
    id: &str,
    source: &TaskCheckout,
    topic: &str,
) -> Result<(), String> {
    let Some(ref wt_name) = source.name else {
        return Err("not an unlocked linked task checkout".to_string());
    };
    if source.locked || source.invalid_reason.is_some() {
        return Err("not an unlocked linked task checkout".to_string());
    }

    // Re-confirm recorded topic and ensure branch is not another task's destination.
    let fresh_store = TaskStore::open(opened, env)?;
    let default_target = fresh_store.config.default_target_branch.clone();
    if let Ok(fresh_task) = fresh_store.read(number) {
        let rel = fresh_store.relative_path(&fresh_task);
        fresh_store.require_clean(&[&rel])?;
        let actual_topic = resolve_task_destination(&fresh_task, &default_target)?;
        if actual_topic != topic {
            return Err(format!(
                "topic changed from {topic:?} to {actual_topic:?}; review and retry"
            ));
        }
    }
    if let Some(ref branch) = source.head.branch {
        if let Some(short) = branch.strip_prefix("refs/heads/") {
            let recorded = fresh_store.committed_topics()?;
            let lower = short.to_ascii_lowercase();
            let mut matched: Option<String> = None;
            for (rec_topic, rec_id) in recorded {
                if rec_topic.to_ascii_lowercase() == lower
                    && matched.as_deref().is_none_or(|m| rec_id.as_str() < m)
                {
                    matched = Some(rec_id);
                }
            }
            if let Some(rec_id) = matched {
                return Err(format!(
                    "branch is the recorded destination for {rec_id}; retarget that task first"
                ));
            }
        }
    }

    let lease_path = checkout_use_lock_path(state_dir, id);
    let _lease = StateLock::try_exclusive(&lease_path).map_err(|e| match e {
        LockError::Busy => "checkout is in use by tasks sh or cleanup".to_string(),
        LockError::Io(msg) => msg,
    })?;
    let merge_lock_path = state_dir.join("merge.lock");
    let _merge_lock = StateLock::try_exclusive(&merge_lock_path).map_err(|e| e.to_string())?;

    let exp_paths = ExpectedWorktreePaths {
        git_dir: source.git_dir.clone(),
        common_dir: source.common_dir.clone(),
        work_dir: source.work_dir.clone(),
    };
    remove_worktree_with_cwd(
        opened,
        env,
        wt_name,
        &exp_paths,
        &source.head,
        true,
        Some(cwd),
    )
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
    let mut sink = std::io::sink();
    merge_task_with_presentation(
        opened,
        env,
        store,
        number,
        custom_worktree,
        sig_env,
        out,
        &mut sink,
        Presentation::default(),
        Presentation::default(),
    )
    .map_err(|e| match e {
        WorkflowError::Message(m) | WorkflowError::Exit { message: m, .. } => m,
        WorkflowError::Interrupted(sig) => format!("interrupted by {}", signal_name(sig)),
        WorkflowError::Reported(_) => format!("merge conflict for task {number}"),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn merge_task_with_presentation(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    number: usize,
    custom_worktree: Option<&Path>,
    sig_env: &SignatureEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
    out_pres: Presentation,
    err_pres: Presentation,
) -> Result<(), WorkflowError> {
    let cwd = opened
        .work_dir
        .as_deref()
        .unwrap_or(opened.common_dir.as_path());
    merge_task_with_presentation_and_cwd(
        opened,
        env,
        store,
        cwd,
        number,
        custom_worktree,
        sig_env,
        out,
        err,
        out_pres,
        err_pres,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn merge_task_with_presentation_and_cwd(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    cwd: &Path,
    number: usize,
    custom_worktree: Option<&Path>,
    sig_env: &SignatureEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
    out_pres: Presentation,
    err_pres: Presentation,
) -> Result<(), WorkflowError> {
    let state_dir = repo_state_dir(&opened.common_dir);
    let _task_lock = acquire_task_lock(&state_dir, &store.config.prefix, number)
        .map_err(WorkflowError::Message)?;
    merge_task_locked(
        opened,
        env,
        store,
        cwd,
        number,
        custom_worktree,
        None,
        sig_env,
        out,
        err,
        out_pres,
        err_pres,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn merge_task_locked(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    cwd: &Path,
    number: usize,
    custom_worktree: Option<&Path>,
    launched_target: Option<&str>,
    sig_env: &SignatureEnv,
    out: &mut dyn Write,
    err: &mut dyn Write,
    out_pres: Presentation,
    err_pres: Presentation,
) -> Result<(), WorkflowError> {
    // Re-open fresh metadata from `refs/heads/tasks` so mid-run edits (such as
    // `Topic:` changes during `tasks run`/`tasks go`) are always observed.
    let fresh_store = TaskStore::open(opened, env)?;
    store.head_id = fresh_store.head_id;
    store.config = fresh_store.config;
    store.checked_out = fresh_store.checked_out;

    let task = store.read_working(number)?;
    let _ = crate::store::parse_status(&task.content)?;
    let id = task.id();
    let default_target = store.config.default_target_branch.clone();
    let topic = resolve_task_destination(&task, &default_target)?;
    if let Some(launched) = launched_target {
        if launched != topic {
            return Err(WorkflowError::Message(format!(
                "{id}: topic changed during the run from {launched:?} to {topic:?}; review and retry with `tasks merge {number}`"
            )));
        }
    }

    let state_dir = repo_state_dir(&opened.common_dir);
    let saved = read_task_session(&state_dir, number)?;
    let source = find_checkout(
        opened,
        cwd,
        env,
        &store.config.prefix,
        number,
        custom_worktree,
        saved.as_ref(),
    )?;

    let (source_branch, source_tip) = match source
        .as_ref()
        .and_then(|c| c.head.branch.clone().zip(c.head.id))
    {
        Some((branch, tip)) => (branch, tip),
        None => {
            let saved_branch = saved
                .as_ref()
                .and_then(|s| (!s.branch.is_empty()).then_some(s.branch.as_str()));
            match retained_task_branch(opened, &id, saved_branch)? {
                Some((branch, tip)) => (branch, tip),
                None => {
                    return Err(WorkflowError::Message(format!(
                        "no implementation branch for {id}; use `tasks run {number}`"
                    )));
                }
            }
        }
    };

    // Validate clean metadata and destination BEFORE acquiring `merge.lock` or
    // mutating any destination branch.
    let _ = store.confirm_merge_destination(number, &topic)?;

    let merge_lock_path = state_dir.join("merge.lock");
    let merge_lock =
        StateLock::acquire_with_timeout(&merge_lock_path, std::time::Duration::from_secs(30))
            .map_err(|e| WorkflowError::Message(e.to_string()))?;

    let dest_tip = resolve_destination_tip(opened, &topic, &default_target)?;

    // Check `already_ancestor` BEFORE rejecting dirty task checkouts or missing
    // signatures, so already-merged dirty checkouts still mark `merged` and
    // print `Kept checkout ...`.
    let already_ancestor = is_ancestor(opened, source_tip, dest_tip)?;

    if !already_ancestor {
        err_pres.print_task_headline(
            err,
            &id,
            &task.title,
            "🔄",
            &format!("{} ", err_pres.paint("Merging", "1;36")),
            &format!(" into local {}...", err_pres.inline(&topic)),
        );
        if let Err(pub_err) = publish_merge(
            opened,
            env,
            store,
            source.as_ref(),
            &source_branch,
            source_tip,
            &task,
            &topic,
            dest_tip,
            sig_env,
            err,
            err_pres,
        ) {
            drop(merge_lock);
            let source_wd = source
                .as_ref()
                .map(|s| s.work_dir.display().to_string())
                .unwrap_or_default();
            let mut claim = match saved {
                Some(rec)
                    if !source_wd.is_empty()
                        && rec.worktree == source_wd
                        && (rec.branch.is_empty() || rec.branch == source_branch) =>
                {
                    rec
                }
                _ => TaskSessionRecord {
                    worktree: source_wd,
                    branch: source_branch.clone(),
                    ..Default::default()
                },
            };

            let (reason_text, ret_err) = match pub_err {
                PublishMergeError::Conflict { where_str } => {
                    err_pres.print_merge_conflict(err, &id, number, &topic, &where_str);
                    let reason = format!(
                        "merge conflict; {topic} is unchanged. In {where_str}, merge {topic}, resolve and commit, then retry with `tasks merge {number}`."
                    );
                    (reason, WorkflowError::Reported(1))
                }
                PublishMergeError::Other(cause) => {
                    let mut msg =
                        format!("{id} needs attention: {cause}\nRetry with `tasks merge {number}`");
                    if !claim.worktree.is_empty() {
                        msg.push_str(&format!(
                            "\nCheckout: {}; session: {}",
                            claim.worktree, claim.session_file
                        ));
                    }
                    (cause, WorkflowError::Message(msg))
                }
            };

            let mut secondary_errors = Vec::new();
            if !claim.worktree.is_empty() {
                claim.reason = short_result(&reason_text);
                if let Err(e) = write_task_session(&state_dir, number, &claim) {
                    secondary_errors.push(e);
                }
            }
            if let Err(e) =
                store.commit_status_for_topic(number, "blocked", None, Some(&topic), sig_env)
            {
                secondary_errors.push(e);
            }
            if !secondary_errors.is_empty() {
                let extra = secondary_errors.join("\n");
                return Err(match ret_err {
                    WorkflowError::Reported(_) => WorkflowError::Message(extra),
                    WorkflowError::Message(mut msg) => {
                        msg.push('\n');
                        msg.push_str(&extra);
                        WorkflowError::Message(msg)
                    }
                    other => other,
                });
            }
            return Err(ret_err);
        }
    }

    drop(merge_lock);

    if let Err(e) = store.commit_status_for_topic(number, "merged", None, Some(&topic), sig_env) {
        return Err(WorkflowError::Message(format!(
            "{id} is in local {topic}, but recording the result failed; rerun `tasks merge {number}`: {e}"
        )));
    }

    if let Some(mut rec) = saved {
        if !rec.reason.is_empty() && (rec.branch.is_empty() || rec.branch == source_branch) {
            rec.reason.clear();
            if let Err(e) = write_task_session(&state_dir, number, &rec) {
                let _ = writeln!(
                    err,
                    "Could not clear the saved failure reason locally: {}",
                    err_pres.text(&e),
                );
            }
        }
    }

    out_pres.print_task_headline(
        out,
        &id,
        &task.title,
        "✅",
        "",
        &format!(
            " {}",
            out_pres.paint(&format!("merged into local {topic}."), "1;32")
        ),
    );

    if let Some(ref src) = source {
        if let Err(reason) =
            auto_remove_merged_checkout(opened, env, cwd, &state_dir, number, &id, src, &topic)
        {
            let _ = writeln!(
                err,
                "Kept checkout {}: {}",
                err_pres.inline(&src.work_dir.display().to_string()),
                err_pres.text(&reason),
            );
        }
    }

    Ok(())
}
