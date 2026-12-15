use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::discovery::{
    ConfigRecord, DiscoveryEnv, OpenHooks, OpenedRepository, has_colocated_jj, open_fail_closed,
    parse_git_bool,
};
use crate::history::tree_ticket_entries;
use crate::inspect::{
    ExpectedWorktreePaths, HeadInfo, IndexAudit, STATUS_INDEX_DELETED, STATUS_INDEX_MODIFIED,
    STATUS_INDEX_NEW, STATUS_INDEX_TYPECHANGE, describe_changes, index_matches_commit,
    open_verified_worktree_with_config_override, read_head, reference_exact,
    remove_created_worktree_admin, remove_worktree_with_config, remove_worktree_with_cwd,
    require_idle, status_and_index_audit_mandatory_untracked, verify_live_worktree_identity,
    write_index_tree,
};
use crate::safe_fs::{
    SafeFsError, VerifiedDirIdentity, capture_verified_dir_identity, create_private_temp_dir,
    read_bounded_regular_file, remove_verified_dir_at_path, remove_verified_empty_dir_at_path,
};
use crate::signing::{parse_signing_policy, sign_payload, verify_merge_signature};
use crate::sparse_merge::{SparseMergeError, merge_clean_into_index, sparse_checkout_trees};
use crate::state::{LockError, StateLock, atomic_write, repo_state_dir};
use crate::store::{
    BRANCH as STORE_BRANCH, Task, TaskStore, archive_bucket, format_id, metadata_lock_path,
    resolve_task_destination,
};
use crate::terminal::{self, Presentation};
use crate::transactions::{
    RefTransaction, RefTxError, SignatureEnv, commit_buffer, evaluate_branch_config,
    extract_commit_signature, resolve_signatures_from_records, write_signed_commit,
};
use crate::worktrees::{
    ActorSignature, CreatedWorktreeAdmin, VerifiedWorktreeIdentity, WorktreeSetupHooks,
    add_detached_worktree_with_committer_and_config_with_hooks, list_worktrees,
    primary_worktree_path,
};

use super::WorkflowError;
use super::hooks::{
    resolve_hooks_dir, resolve_hooks_dir_from_records, run_hook_if_present_streaming,
};
use super::paths::PathFormatter;
use super::sessions::{
    TaskSessionRecord, acquire_task_lock, read_task_session, write_task_session,
};
use super::worktrees::{
    TaskCheckout, checkout_use_lock_path, find_checkout, is_ancestor, resolve_canonical_path,
    retained_task_branch,
};

fn find_destination_checkout_once(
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
        let expected_git_dir = resolve_canonical_path(
            &opened.common_dir.join("worktrees").join(&wt.name),
        )
        .map_err(|e| {
            format!(
                "cannot locate {topic} with invalid checkout {} ({e}); inspect `git worktree list`",
                wt.path.display()
            )
        })?;
        let wt_open = open_fail_closed(&wt.path, env, &OpenHooks::default())
            .map_err(|e| format!("inspect linked checkout {}: {e}", wt.path.display()))?;
        if wt_open.common_dir != opened.common_dir || wt_open.git_dir != expected_git_dir {
            return Err(format!(
                "cannot locate {topic} with invalid checkout {} (invalid .git link; expected gitdir {}); inspect `git worktree list`",
                wt.path.display(),
                expected_git_dir.display()
            ));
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

/// Locate any primary or linked worktree currently checked out to `dest_ref`.
/// Fails closed if any linked worktree registration is invalid or if `dest_ref`
/// is checked out in multiple worktrees, while tolerating brief transient
/// mid-creation/mid-removal windows from concurrent unlocked merge workers.
fn find_destination_checkout(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    dest_ref: &str,
    topic: &str,
) -> Result<Option<OpenedRepository>, String> {
    const RETRY_DELAYS_MS: &[u64] = &[5, 10, 20, 30, 50, 50, 50];
    let mut attempt = 0usize;
    loop {
        match find_destination_checkout_once(opened, env, dest_ref, topic) {
            Ok(found) => return Ok(found),
            Err(err) => {
                if err.contains("checked out in multiple worktrees")
                    || attempt >= RETRY_DELAYS_MS.len()
                {
                    return Err(err);
                }
                std::thread::sleep(std::time::Duration::from_millis(RETRY_DELAYS_MS[attempt]));
                attempt += 1;
            }
        }
    }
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
    let (changes, audit) = status_and_index_audit_mandatory_untracked(opened, false, None)?;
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
/// can verify them under the publication lock.
fn destination_changes(dest_open: &OpenedRepository, topic: &str) -> Result<bool, String> {
    require_idle(dest_open, None)?;
    let (changes, audit) = status_and_index_audit_mandatory_untracked(dest_open, false, None)?;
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
    StaleMetadata(String),
    Other(String),
}

impl From<String> for PublishMergeError {
    fn from(msg: String) -> Self {
        Self::Other(msg)
    }
}

const MAX_DEST_RETRIES: usize = 32;
const MAX_METADATA_RETRIES: usize = 16;
const STORE_REF_LOCK_RETRY_TIMEOUT: Duration = Duration::from_secs(2);
const STORE_REF_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, PartialEq, Eq)]
struct TaskMetadataFingerprint {
    config_entry: (u32, gix::ObjectId),
    gitattributes_entry: Option<(u32, gix::ObjectId)>,
    ticket_entries: Vec<(String, u32, gix::ObjectId, bool)>,
}

fn capture_task_metadata_fingerprint(
    opened: &OpenedRepository,
    revision: gix::ObjectId,
    prefix: &str,
    number: usize,
) -> Result<TaskMetadataFingerprint, String> {
    let tree_id = opened
        .repo
        .find_commit(revision)
        .map_err(|e| format!("read {STORE_BRANCH} commit: {e}"))?
        .tree_id()
        .map_err(|e| format!("read {STORE_BRANCH} tree: {e}"))?
        .detach();
    let obj = opened
        .repo
        .find_object(tree_id)
        .map_err(|e| format!("read {STORE_BRANCH} tree: {e}"))?;
    let hash_kind = opened.repo.object_hash();

    let mut config_entry: Option<(u32, gix::ObjectId)> = None;
    let mut gitattributes_entry: Option<(u32, gix::ObjectId)> = None;
    for e in gix::objs::TreeRefIter::from_bytes(&obj.data, hash_kind) {
        let e = e.map_err(|err| format!("parse {STORE_BRANCH} tree: {err}"))?;
        if e.filename == b".tasks.yml" {
            if !matches!(
                e.mode.kind(),
                gix::objs::tree::EntryKind::Blob | gix::objs::tree::EntryKind::BlobExecutable
            ) {
                return Err(format!(
                    ".tasks.yml on {STORE_BRANCH} must be a regular file"
                ));
            }
            config_entry = Some((e.mode.value() as u32, e.oid.to_owned()));
        } else if e.filename == b".gitattributes" {
            gitattributes_entry = Some((e.mode.value() as u32, e.oid.to_owned()));
        }
    }
    let config_entry =
        config_entry.ok_or_else(|| format!("missing .tasks.yml on {STORE_BRANCH}"))?;

    let bucket = archive_bucket(number);
    let ticket_prefix = format!("{} ", format_id(prefix, number));
    let mut ticket_entries: Vec<(String, u32, gix::ObjectId, bool)> =
        tree_ticket_entries(opened, revision, &bucket, &ticket_prefix)?
            .into_iter()
            .map(|entry| (entry.name, entry.mode, entry.id, entry.invalid_utf8))
            .collect();
    ticket_entries.sort();

    Ok(TaskMetadataFingerprint {
        config_entry,
        gitattributes_entry,
        ticket_entries,
    })
}

/// Check whether `refs/heads/tasks` still matches the pre-hook pinned
/// fingerprint for this task (used when a concurrent update moved
/// `refs/heads/tasks` while unlocked, e.g. a sibling parallel worker).
fn verify_metadata_still_unchanged(
    opened: &OpenedRepository,
    prefix: &str,
    number: usize,
    pinned_head: gix::ObjectId,
    expected_fp: &TaskMetadataFingerprint,
    stale_err: String,
) -> Result<gix::ObjectId, PublishMergeError> {
    let current = reference_exact(opened, STORE_BRANCH)
        .ok()
        .and_then(|t| t.id)
        .ok_or_else(|| PublishMergeError::StaleMetadata(stale_err.clone()))?;
    if current == pinned_head {
        return Ok(pinned_head);
    }
    let current_fp = capture_task_metadata_fingerprint(opened, current, prefix, number)
        .map_err(|_| PublishMergeError::StaleMetadata(stale_err.clone()))?;
    if &current_fp != expected_fp {
        return Err(PublishMergeError::StaleMetadata(stale_err));
    }
    Ok(current)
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
    let Ok((changes, audit)) = status_and_index_audit_mandatory_untracked(int_open, true, None)
    else {
        return;
    };
    if audit.has_assume_valid
        || audit.has_skip_worktree
        || audit.has_intent_to_add
        || audit.has_gitlink
        || audit.has_conflicts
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

/// Derive temporary integration worktree config records from `dest_records`.
/// Omits worktree-private sparse-checkout toggles because the temporary detached
/// integration worktree is always a full checkout without an
/// `info/sparse-checkout` file of its own (Phase 2 applies any destination
/// sparse-checkout policy on `dest_open`).
fn integration_worktree_records(dest_records: &[ConfigRecord]) -> Vec<ConfigRecord> {
    dest_records
        .iter()
        .filter(|rec| {
            !matches!(
                rec.key.as_str(),
                "core.sparsecheckout" | "core.sparsecheckoutcone"
            )
        })
        .cloned()
        .collect()
}

fn cleanup_failed_integration_worktree_setup(
    int_parent_id: &VerifiedDirIdentity,
    created_admin: Option<&CreatedWorktreeAdmin>,
) {
    let _ = remove_verified_dir_at_path(int_parent_id, "integration tempdir identity changed");
    if let Some(admin) = created_admin {
        let _ = remove_created_worktree_admin(admin);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CreatedIntegrationWorktree {
    int_parent_id: VerifiedDirIdentity,
    work_dir: PathBuf,
    identity: VerifiedWorktreeIdentity,
}

type IntegrationWorktreeHook<'a> = &'a dyn Fn(&CreatedIntegrationWorktree) -> Result<(), String>;

#[derive(Default)]
struct IntegrationWorktreeHooks<'a> {
    setup: WorktreeSetupHooks<'a>,
    after_setup_before_open: Option<IntegrationWorktreeHook<'a>>,
    open: OpenHooks<'a>,
    before_remove: Option<IntegrationWorktreeHook<'a>>,
}

#[allow(clippy::too_many_arguments)]
fn setup_integration_worktree_with_hooks(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    int_parent: &Path,
    int_name: &str,
    dest_tip: gix::ObjectId,
    committer: &ActorSignature,
    int_records: &[ConfigRecord],
    hooks: &WorktreeSetupHooks<'_>,
) -> Result<CreatedIntegrationWorktree, PublishMergeError> {
    let int_parent_id = capture_verified_dir_identity(int_parent)
        .map_err(|e| PublishMergeError::Other(format!("verify integration tempdir: {e}")))?;
    let int_dir = int_parent.join("worktree");
    let created = match add_detached_worktree_with_committer_and_config_with_hooks(
        opened,
        env,
        int_name,
        &int_dir,
        dest_tip,
        committer,
        Some(int_records),
        None,
        hooks,
    ) {
        Ok(created) => created,
        Err(setup_err) => {
            cleanup_failed_integration_worktree_setup(
                &int_parent_id,
                setup_err.created_admin.as_deref(),
            );
            return Err(PublishMergeError::Other(setup_err.message));
        }
    };
    Ok(CreatedIntegrationWorktree {
        int_parent_id,
        work_dir: created.work_dir,
        identity: created.identity,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_merge_commit(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    dest_records: &[ConfigRecord],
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
    paths: &PathFormatter,
) -> Result<gix::ObjectId, PublishMergeError> {
    build_merge_commit_with_hooks(
        opened,
        env,
        dest_records,
        crypto_dir,
        sig_policy,
        source_where,
        source_tip,
        dest_tip,
        task_id,
        task_title,
        sig_env,
        err,
        err_pres,
        paths,
        &IntegrationWorktreeHooks::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_merge_commit_with_hooks(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    dest_records: &[ConfigRecord],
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
    paths: &PathFormatter,
    hooks: &IntegrationWorktreeHooks<'_>,
) -> Result<gix::ObjectId, PublishMergeError> {
    let initial_sigs = resolve_signatures_from_records(dest_records, sig_env)?;
    let int_records = integration_worktree_records(dest_records);
    let int_parent = create_private_temp_dir(&std::env::temp_dir(), "tasks-integrate-")
        .map_err(|e| PublishMergeError::Other(format!("create integration tempdir: {e}")))?;
    let int_name = int_parent
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tasks-integrate")
        .to_owned();
    let created = setup_integration_worktree_with_hooks(
        opened,
        env,
        &int_parent,
        &int_name,
        dest_tip,
        &initial_sigs.committer,
        &int_records,
        &hooks.setup,
    )?;

    let expected_paths = ExpectedWorktreePaths {
        git_dir: opened.common_dir.join("worktrees").join(&int_name),
        common_dir: opened.common_dir.clone(),
        work_dir: created.work_dir.clone(),
    };
    let mut expected_head = HeadInfo {
        branch: None,
        id: Some(dest_tip),
    };
    let mut merged_tree: Option<gix::ObjectId> = None;
    let mut committed = false;
    let mut opened_int: Option<OpenedRepository> = None;

    let merge_res = (|| -> Result<gix::ObjectId, PublishMergeError> {
        if let Some(hook) = hooks.after_setup_before_open {
            hook(&created)?;
        }

        // Open the detached integration worktree directly with destination
        // branch / worktree config so `[includeIf "onbranch:<dest>"]` and
        // destination `config.worktree` settings take effect for preflight,
        // 3-way merge creation, and pre-merge hooks without evaluating
        // scratch-only gitdir includes, while enforcing both the checkout and
        // admin identities verified by setup before any mutation occurs.
        let int_open = open_verified_worktree_with_config_override(
            &created.work_dir,
            &int_name,
            &created.identity,
            env,
            &hooks.open,
            &int_records,
        )?;
        opened_int = Some(int_open);
        let int_open = opened_int.as_ref().unwrap();

        let initial_tree = merge_clean_into_index(int_open, source_tip).map_err(|e| match e {
            SparseMergeError::Conflict => PublishMergeError::Conflict {
                where_str: source_where.to_owned(),
            },
            other => PublishMergeError::Other(other.to_string()),
        })?;
        merged_tree = Some(initial_tree);

        // Run `pre-merge-commit` hook before writing `MERGE_MSG`.
        let ran_pre_merge =
            run_hook_if_present_streaming(int_open, env, "pre-merge-commit", &[], err)?;

        // Write `MERGE_MSG` with `Merge <ID>: <title>\n`.
        let msg_path = int_open.git_dir.join("MERGE_MSG");
        let initial_msg = format!("Merge {task_id}: {task_title}\n");
        atomic_write(&msg_path, initial_msg.as_bytes())?;
        let msg_path_str = msg_path.to_string_lossy().into_owned();

        // Run `prepare-commit-msg <MERGE_MSG> merge` and `commit-msg <MERGE_MSG>`.
        let ran_prepare_msg = run_hook_if_present_streaming(
            int_open,
            env,
            "prepare-commit-msg",
            &[&msg_path_str, "merge"],
            err,
        )?;
        let ran_commit_msg =
            run_hook_if_present_streaming(int_open, env, "commit-msg", &[&msg_path_str], err)?;

        // Re-read `MERGE_MSG` fail-closed (regular file, no symlinks/FIFOs) and
        // rebuild the on-disk index tree only if a hook ran and may have edited it.
        let (msg_bytes, _) = read_bounded_regular_file(&msg_path, true, 16 << 20)
            .map_err(|e| PublishMergeError::Other(format!("read MERGE_MSG: {e}")))?;
        let msg = String::from_utf8(msg_bytes)
            .map_err(|_| PublishMergeError::Other("MERGE_MSG must be valid UTF-8".to_string()))?;
        let tree_id = if ran_pre_merge || ran_prepare_msg || ran_commit_msg {
            write_index_tree(int_open)?
        } else {
            initial_tree
        };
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
        if !committed
            && verify_live_worktree_identity(
                &created.work_dir,
                &int_name,
                &created.identity,
                int_open,
            )
            .is_ok()
        {
            cleanup_aborted_merge(int_open, &expected_head, source_tip, mt, dest_tip);
        }
    }
    drop(opened_int);

    if let Some(hook) = hooks.before_remove {
        if let Err(e) = hook(&created) {
            let _ = writeln!(
                err,
                "Kept temporary merge checkout {}: {}",
                err_pres.inline(&paths.format_path(&created.work_dir)),
                err_pres.text(&e),
            );
            return merge_res;
        }
    }

    // Safely remove temporary integration worktree only if both checkout and
    // admin identities still match what setup verified; keep it if identities
    // changed or hooks left untracked/unstaged/ignored files or unexpected state.
    if let Err(e) = remove_worktree_with_config(
        opened,
        env,
        &int_name,
        &expected_paths,
        &expected_head,
        false,
        Some(&int_records),
        Some(&created.identity),
    ) {
        let _ = writeln!(
            err,
            "Kept temporary merge checkout {}: {}",
            err_pres.inline(&paths.format_path(&created.work_dir)),
            err_pres.text(&e),
        );
    } else {
        let _ = remove_verified_empty_dir_at_path(
            &created.int_parent_id,
            "integration tempdir identity changed",
        );
    }
    merge_res
}

enum Phase2PrepareOutcome<T> {
    Prepared(T),
    RetryDest,
}

fn prepare_phase2_ref_transaction<T>(
    dest_ref: &str,
    pinned_metadata_head: &mut gix::ObjectId,
    mut prepare_tx: impl FnMut(gix::ObjectId) -> Result<T, RefTxError>,
    mut verify_unchanged: impl FnMut(gix::ObjectId, String) -> Result<gix::ObjectId, PublishMergeError>,
    mut wait_for_store_ref_lock: impl FnMut() -> bool,
) -> Result<Phase2PrepareOutcome<T>, PublishMergeError> {
    let mut meta_attempt = 0usize;
    loop {
        match prepare_tx(*pinned_metadata_head) {
            Ok(tx) => return Ok(Phase2PrepareOutcome::Prepared(tx)),
            Err(RefTxError::Changed { ref name, .. }) if name == dest_ref => {
                return Ok(Phase2PrepareOutcome::RetryDest);
            }
            Err(ref tx_err @ RefTxError::Changed { ref name, .. }) if name == STORE_BRANCH => {
                if meta_attempt >= MAX_METADATA_RETRIES {
                    return Err(PublishMergeError::StaleMetadata(tx_err.to_string()));
                }
                meta_attempt += 1;
                let next_head = verify_unchanged(*pinned_metadata_head, tx_err.to_string())?;
                if next_head == *pinned_metadata_head {
                    return Err(PublishMergeError::StaleMetadata(tx_err.to_string()));
                }
                *pinned_metadata_head = next_head;
            }
            Err(ref tx_err @ RefTxError::Locked { ref name, .. }) if name == STORE_BRANCH => {
                // An external Git process not coordinating on `metadata_lock_path`
                // may transiently hold `refs/heads/tasks.lock`. Retry briefly
                // before failing so transient external updates settle cleanly.
                if !wait_for_store_ref_lock() {
                    return Err(PublishMergeError::Other(tx_err.to_string()));
                }
            }
            Err(tx_err) => {
                return Err(PublishMergeError::Other(tx_err.to_string()));
            }
        }
    }
}

enum PublishMergeOutcome {
    Published { updated_dest_checkout: bool },
    AlreadyMerged,
}

#[allow(clippy::too_many_arguments)]
fn publish_merge(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    state_dir: &Path,
    source: Option<&TaskCheckout>,
    source_branch: &str,
    source_tip: gix::ObjectId,
    task: &Task,
    topic: &str,
    default_target: &str,
    initial_dest_tip: gix::ObjectId,
    initial_metadata_head: gix::ObjectId,
    metadata_fingerprint: &TaskMetadataFingerprint,
    task_rel_path: &str,
    sig_env: &SignatureEnv,
    err: &mut dyn Write,
    err_pres: Presentation,
    paths: &PathFormatter,
) -> Result<PublishMergeOutcome, PublishMergeError> {
    let id = task.id();
    let dest_ref = format!("refs/heads/{topic}");
    let merge_lock_path = state_dir.join("merge.lock");
    let meta_lock_path = metadata_lock_path(&opened.common_dir);
    let mut dest_tip = initial_dest_tip;
    let mut pinned_metadata_head = initial_metadata_head;
    let mut published_dest: Option<OpenedRepository> = None;

    for dest_attempt in 0..=MAX_DEST_RETRIES {
        // Phase 1 (unlocked): validate source/destination, evaluate target
        // branch config & signatures, and prepare the merge commit including
        // external pre-commit hooks (`pre-merge-commit`, `prepare-commit-msg`,
        // `commit-msg`) without holding `merge.lock` (ADR-0009).
        if let Some(src) = source {
            unchanged_source(src, env)?;
        }

        let dest_checkout = find_destination_checkout(opened, env, &dest_ref, topic)?;
        if let Some(ref dest_open) = dest_checkout {
            if destination_changes(dest_open, topic).is_err() {
                // Another worker holding `merge.lock` may be mid-checkout of
                // the destination worktree. Wait for `merge.lock` and re-check
                // whether `dest_ref` advanced or the worktree is genuinely dirty.
                let probe_lock = StateLock::acquire_with_timeout(
                    &merge_lock_path,
                    std::time::Duration::from_secs(30),
                )
                .map_err(|e| PublishMergeError::Other(e.to_string()))?;
                let current_dest_tip = resolve_destination_tip(opened, topic, default_target)?;
                if current_dest_tip != dest_tip {
                    if is_ancestor(opened, source_tip, current_dest_tip)? {
                        let stale_msg =
                            format!("reference {STORE_BRANCH} changed while merging {id}; retry");
                        let _ = verify_metadata_still_unchanged(
                            opened,
                            &store.config.prefix,
                            task.number,
                            pinned_metadata_head,
                            metadata_fingerprint,
                            stale_msg,
                        )?;
                        drop(probe_lock);
                        return Ok(PublishMergeOutcome::AlreadyMerged);
                    }
                    drop(probe_lock);
                    if dest_attempt == MAX_DEST_RETRIES {
                        return Err(PublishMergeError::Other(format!(
                            "{topic} changed concurrently during merge; retry"
                        )));
                    }
                    dest_tip = current_dest_tip;
                    continue;
                }
                let recheck = destination_changes(dest_open, topic);
                drop(probe_lock);
                if let Err(recheck_err) = recheck {
                    return Err(PublishMergeError::Other(recheck_err));
                }
            }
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
            .map_err(|e| {
                PublishMergeError::Other(format!("verify incoming commit signature: {e}"))
            })?;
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
                paths,
            )?
        };

        let sigs = resolve_signatures_from_records(&dest_records, sig_env)?;

        // Phase 2 (locked): acquire `merge.lock` ONLY for destination checkout
        // synchronization and CAS `RefTransaction::commit`.
        let merge_lock =
            StateLock::acquire_with_timeout(&merge_lock_path, std::time::Duration::from_secs(30))
                .map_err(|e| PublishMergeError::Other(e.to_string()))?;

        // Re-check destination tip concurrency in case `dest_ref` moved while unlocked.
        let current_dest_tip = resolve_destination_tip(opened, topic, default_target)?;
        if current_dest_tip != dest_tip {
            if is_ancestor(opened, source_tip, current_dest_tip)? {
                let stale_msg =
                    format!("reference {STORE_BRANCH} changed while merging {id}; retry");
                let _ = verify_metadata_still_unchanged(
                    opened,
                    &store.config.prefix,
                    task.number,
                    pinned_metadata_head,
                    metadata_fingerprint,
                    stale_msg,
                )?;
                drop(merge_lock);
                return Ok(PublishMergeOutcome::AlreadyMerged);
            }
            drop(merge_lock);
            if dest_attempt == MAX_DEST_RETRIES {
                return Err(PublishMergeError::Other(format!(
                    "{topic} changed concurrently during merge; retry"
                )));
            }
            dest_tip = current_dest_tip;
            continue;
        }

        // Coordinate the brief, hook-free Phase 2 publication section with
        // `metadata_lock_path` (always acquired AFTER `merge.lock` so lock
        // order is strictly `task_lock` -> `checkout_use_lock` -> `merge.lock`
        // -> `metadata_lock` -> ref locks, and neither lock is ever held
        // across external Git hooks per ADR-0009).
        let metadata_lock =
            StateLock::acquire_with_timeout(&meta_lock_path, Duration::from_secs(30))
                .map_err(|e| PublishMergeError::Other(e.to_string()))?;

        // Pin pre-hook `metadata_head` directly in `RefTransaction::prepare`
        // without re-snapshotting `refs/heads/tasks` after hooks (ADR-0009).
        let lock_deadline = Instant::now() + STORE_REF_LOCK_RETRY_TIMEOUT;
        let prepare_res = prepare_phase2_ref_transaction(
            &dest_ref,
            &mut pinned_metadata_head,
            |meta_head| {
                let mut expected = BTreeMap::new();
                expected.insert(dest_ref.clone(), Some(dest_tip));
                expected.insert(source_branch.to_owned(), Some(source_tip));
                expected.insert(STORE_BRANCH.to_string(), Some(meta_head));
                RefTransaction::prepare(
                    opened,
                    Some(&dest_ref),
                    Some(merged),
                    &expected,
                    Some(sigs.committer.clone()),
                    "task merge",
                )
            },
            |cur_head, err_msg| {
                verify_metadata_still_unchanged(
                    opened,
                    &store.config.prefix,
                    task.number,
                    cur_head,
                    metadata_fingerprint,
                    err_msg,
                )
            },
            || {
                if Instant::now() >= lock_deadline {
                    return false;
                }
                std::thread::sleep(STORE_REF_LOCK_RETRY_INTERVAL);
                true
            },
        );
        store.head_id = pinned_metadata_head;
        let tx = match prepare_res? {
            Phase2PrepareOutcome::Prepared(tx) => tx,
            Phase2PrepareOutcome::RetryDest => {
                drop(metadata_lock);
                drop(merge_lock);
                if dest_attempt == MAX_DEST_RETRIES {
                    return Err(PublishMergeError::Other(format!(
                        "{topic} changed concurrently during merge; retry"
                    )));
                }
                dest_tip = resolve_destination_tip(opened, topic, default_target)?;
                if is_ancestor(opened, source_tip, dest_tip)? {
                    let stale_msg =
                        format!("reference {STORE_BRANCH} changed while merging {id}; retry");
                    let _ = verify_metadata_still_unchanged(
                        opened,
                        &store.config.prefix,
                        task.number,
                        pinned_metadata_head,
                        metadata_fingerprint,
                        stale_msg,
                    )?;
                    return Ok(PublishMergeOutcome::AlreadyMerged);
                }
                continue;
            }
        };

        // Refresh store state under `metadata_lock` and the pinned ref lock so
        // any newly materialized `tasks/` checkout is validated and confirmed
        // to match `pinned_metadata_head`, then verify hooks did not leave
        // uncommitted edits on this ticket in `tasks/`.
        let fresh_store = TaskStore::open(opened, env).map_err(PublishMergeError::StaleMetadata)?;
        if fresh_store.head_id != pinned_metadata_head {
            return Err(PublishMergeError::StaleMetadata(format!(
                "reference {STORE_BRANCH} changed while merging {id}; retry"
            )));
        }
        store.head_id = fresh_store.head_id;
        store.config = fresh_store.config;
        store.checked_out = fresh_store.checked_out;
        store
            .require_clean(&[task_rel_path])
            .map_err(PublishMergeError::StaleMetadata)?;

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

        // Validate the destination's winning `core.hooksPath` under the
        // publication locks before changing the worktree or ref, even for
        // fast-forwards or unchecked-out destinations that skip hooks.
        match &current_dest {
            Some(dest_open) => resolve_hooks_dir(dest_open, env)?,
            None => {
                let current_dest_records = evaluate_branch_config(opened, env, &dest_ref)?;
                resolve_hooks_dir_from_records(
                    &current_dest_records,
                    env,
                    &opened.common_dir,
                    None,
                )?
            }
        };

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

        // Drop `metadata_lock` and `merge.lock` BEFORE invoking external
        // `post-merge` hook (ADR-0009).
        drop(metadata_lock);
        drop(merge_lock);
        published_dest = current_dest;
        break;
    }

    // Phase 3 (unlocked): run `post-merge` ONLY when a merge was published AND
    // a destination checkout exists (never fall back to caller/task worktree).
    // Failure is a warning only — the merge is already published.
    if let Some(ref dest_open) = published_dest {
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

    Ok(PublishMergeOutcome::Published {
        updated_dest_checkout: published_dest.is_some(),
    })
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
    let Some(ref branch) = source.head.branch else {
        return Err("not an unlocked linked task checkout".to_string());
    };
    let Some(head_id) = source.head.id else {
        return Err("task checkout has no commit".to_string());
    };

    let lease_path = checkout_use_lock_path(state_dir, id);
    let _lease = StateLock::try_exclusive(&lease_path).map_err(|e| match e {
        LockError::Busy => "checkout is in use by tasks sh or cleanup".to_string(),
        LockError::Io(msg) => msg,
    })?;
    let merge_lock_path = state_dir.join("merge.lock");
    let _merge_lock = StateLock::acquire_with_timeout(&merge_lock_path, Duration::from_secs(30))
        .map_err(|e| e.to_string())?;
    let meta_lock_path = metadata_lock_path(&opened.common_dir);
    let _metadata_lock = StateLock::acquire_with_timeout(&meta_lock_path, Duration::from_secs(30))
        .map_err(|e| e.to_string())?;

    // Open fresh metadata and pin source branch, destination ref, and
    // `refs/heads/tasks` during verification and removal (matching `cleanup`).
    let fresh_store = TaskStore::open(opened, env)?;
    let metadata_head = fresh_store.current_head_id()?;
    if metadata_head != fresh_store.head_id {
        return Err("task metadata changed during merge cleanup; retry".to_string());
    }
    let dest_ref = format!("refs/heads/{topic}");
    let dest_tip =
        resolve_destination_tip(opened, topic, &fresh_store.config.default_target_branch)?;
    let mut expected = BTreeMap::new();
    expected.insert(branch.clone(), Some(head_id));
    expected.insert(dest_ref, Some(dest_tip));
    expected.insert(STORE_BRANCH.to_string(), Some(metadata_head));
    let _refs = RefTransaction::lock_refs(opened, &expected).map_err(|e| e.to_string())?;

    if !is_ancestor(opened, head_id, dest_tip)? {
        return Err(format!("branch is not merged into local {topic}"));
    }

    // Re-confirm recorded topic (failing closed on ticket read errors) and
    // ensure branch is not another task's committed or uncommitted destination.
    if let Some(fresh_task) = fresh_store.read_optional(number)? {
        let rel = fresh_store.relative_path(&fresh_task);
        fresh_store.require_clean(&[&rel])?;
        let actual_topic = resolve_task_destination(&fresh_task, &fresh_store.config)?;
        if actual_topic != topic {
            return Err(format!(
                "topic changed from {topic:?} to {actual_topic:?}; review and retry"
            ));
        }
    }
    if let Some(short) = branch.strip_prefix("refs/heads/") {
        let recorded = fresh_store.recorded_topics()?;
        let lower = short.to_lowercase();
        let mut matched: Option<String> = None;
        for (rec_topic, rec_id) in recorded {
            if rec_topic.to_lowercase() == lower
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
    let paths = PathFormatter::for_env(cwd, env);
    let _task_lock = acquire_task_lock(&state_dir, &store.config.prefix, number, &paths)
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
    let topic = resolve_task_destination(&task, &store.config)?;
    if let Some(launched) = launched_target {
        if launched != topic {
            return Err(WorkflowError::Message(format!(
                "{id}: topic changed during the run from {launched:?} to {topic:?}; review and retry with `tasks merge {number}`"
            )));
        }
    }

    let paths = PathFormatter::for_env(cwd, env);
    let state_dir = repo_state_dir(&opened.common_dir);
    let saved = read_task_session(&state_dir, number)?;
    let source = find_checkout(
        opened,
        cwd,
        env,
        &store.config.prefix,
        &store.config.task_branch_prefix,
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
            match retained_task_branch(opened, &store.config.task_branch_prefix, &id, saved_branch)?
            {
                Some((branch, tip)) => (branch, tip),
                None => {
                    return Err(WorkflowError::Message(format!(
                        "no implementation branch for {id}; use `tasks run {number}`"
                    )));
                }
            }
        }
    };

    // Validate clean metadata and destination BEFORE running any external Git
    // hooks, acquiring `merge.lock`, or mutating any destination branch, and
    // retain the confirmed `metadata_head` to pin in `RefTransaction::prepare`.
    let metadata_head = store.confirm_merge_destination(number, &topic)?;
    let metadata_fingerprint =
        capture_task_metadata_fingerprint(opened, metadata_head, &store.config.prefix, number)
            .map_err(WorkflowError::Message)?;
    let task_rel_path = match metadata_fingerprint.ticket_entries.as_slice() {
        [(rel, _, _, false)] if !rel.contains('/') => rel.clone(),
        _ => {
            return Err(WorkflowError::Message(format!(
                "task metadata for {id} changed during destination confirmation; retry"
            )));
        }
    };

    let dest_tip = resolve_destination_tip(opened, &topic, &default_target)?;

    // Check `already_ancestor` BEFORE rejecting dirty task checkouts or missing
    // signatures, so already-merged dirty checkouts still mark `merged` and
    // print `Kept checkout ...`.
    let already_ancestor = is_ancestor(opened, source_tip, dest_tip)?;

    let mut published_without_checkout = false;
    if !already_ancestor {
        err_pres.print_task_headline(
            err,
            &id,
            &task.title,
            "🔄",
            &format!("{} ", err_pres.paint("Merging", "1;36")),
            &format!(" into local {}...", err_pres.inline(&topic)),
        );
        match publish_merge(
            opened,
            env,
            store,
            &state_dir,
            source.as_ref(),
            &source_branch,
            source_tip,
            &task,
            &topic,
            &default_target,
            dest_tip,
            metadata_head,
            &metadata_fingerprint,
            &task_rel_path,
            sig_env,
            err,
            err_pres,
            &paths,
        ) {
            Ok(PublishMergeOutcome::Published {
                updated_dest_checkout,
            }) => {
                published_without_checkout = !updated_dest_checkout;
            }
            Ok(PublishMergeOutcome::AlreadyMerged) => {}
            Err(pub_err) => {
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

                if let PublishMergeError::StaleMetadata(cause) = pub_err {
                    let mut msg =
                        format!("{id} needs attention: {cause}\nRetry with `tasks merge {number}`");
                    if !claim.worktree.is_empty() {
                        msg.push_str(&format!(
                            "\nCheckout: {}; session: {}",
                            paths.format(&claim.worktree),
                            paths.format(&claim.session_file)
                        ));
                    }
                    return Err(WorkflowError::Message(msg));
                }

                let (reason_text, ret_err) = match pub_err {
                    PublishMergeError::Conflict { where_str } => {
                        let where_disp = paths.format(&where_str);
                        err_pres.print_merge_conflict(err, &id, number, &topic, &where_disp);
                        let reason = format!(
                            "merge conflict; {topic} is unchanged. In {where_str}, merge {topic}, resolve and commit, then retry with `tasks merge {number}`."
                        );
                        (reason, WorkflowError::Reported(1))
                    }
                    PublishMergeError::Other(cause) => {
                        let mut msg = format!(
                            "{id} needs attention: {cause}\nRetry with `tasks merge {number}`"
                        );
                        if !claim.worktree.is_empty() {
                            msg.push_str(&format!(
                                "\nCheckout: {}; session: {}",
                                paths.format(&claim.worktree),
                                paths.format(&claim.session_file)
                            ));
                        }
                        (cause, WorkflowError::Message(msg))
                    }
                    PublishMergeError::StaleMetadata(_) => unreachable!(),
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
    }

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

    if published_without_checkout && has_colocated_jj(opened) {
        let safe_topic = out_pres.inline(&topic);
        let _ = writeln!(
            out,
            "Note: local {safe_topic} was updated without moving the Jujutsu working copy; run `jj new {safe_topic}` or `jj rebase -d {safe_topic}` to update `@`."
        );
    }

    if let Some(ref src) = source {
        if let Err(reason) =
            auto_remove_merged_checkout(opened, env, cwd, &state_dir, number, &id, src, &topic)
        {
            let _ = writeln!(
                err,
                "Kept checkout {}: {}",
                err_pres.inline(&paths.format_path(&src.work_dir)),
                err_pres.text(&reason),
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    fn oid(byte: u8) -> gix::ObjectId {
        gix::ObjectId::Sha1([byte; 20])
    }

    #[test]
    fn phase2_prepare_retries_transient_store_ref_lock_and_catches_up_after_advance() {
        let mut pinned = oid(1);
        let advanced = oid(2);
        let mut scripted: VecDeque<Result<&'static str, RefTxError>> = VecDeque::from([
            Err(RefTxError::Locked {
                name: STORE_BRANCH.to_string(),
                detail: "busy 1".to_string(),
            }),
            Err(RefTxError::Locked {
                name: STORE_BRANCH.to_string(),
                detail: "busy 2".to_string(),
            }),
            Err(RefTxError::Changed {
                name: STORE_BRANCH.to_string(),
                expected: Some(oid(1)),
                actual: advanced.to_string(),
            }),
            Ok("prepared-tx"),
        ]);
        let mut seen_heads = Vec::new();
        let mut wait_calls = 0usize;
        let mut verify_calls = 0usize;

        let outcome = prepare_phase2_ref_transaction(
            "refs/heads/main",
            &mut pinned,
            |head| {
                seen_heads.push(head);
                scripted.pop_front().expect("scripted prepare result")
            },
            |cur_head, _| {
                verify_calls += 1;
                assert_eq!(cur_head, oid(1));
                Ok(advanced)
            },
            || {
                wait_calls += 1;
                true
            },
        );

        assert!(matches!(
            outcome,
            Ok(Phase2PrepareOutcome::Prepared("prepared-tx"))
        ));
        assert_eq!(wait_calls, 2);
        assert_eq!(verify_calls, 1);
        assert_eq!(pinned, advanced);
        assert_eq!(seen_heads, vec![oid(1), oid(1), oid(1), advanced]);
    }

    #[test]
    fn phase2_prepare_fails_when_store_ref_lock_retry_budget_exhausted() {
        let mut pinned = oid(1);
        let mut attempts = 0usize;
        let mut wait_calls = 0usize;

        let res: Result<Phase2PrepareOutcome<()>, PublishMergeError> =
            prepare_phase2_ref_transaction(
                "refs/heads/main",
                &mut pinned,
                |_| {
                    attempts += 1;
                    Err(RefTxError::Locked {
                        name: STORE_BRANCH.to_string(),
                        detail: "still locked".to_string(),
                    })
                },
                |_, _| panic!("verify_unchanged must not run for RefTxError::Locked"),
                || {
                    wait_calls += 1;
                    wait_calls < 3
                },
            );

        assert_eq!(attempts, 3);
        assert_eq!(wait_calls, 3);
        match res {
            Err(PublishMergeError::Other(msg)) => {
                assert!(
                    msg.contains(STORE_BRANCH) && msg.contains("still locked"),
                    "{msg}"
                );
            }
            _ => panic!("expected PublishMergeError::Other on lock timeout"),
        }
    }

    #[test]
    fn phase2_prepare_does_not_retry_lock_on_non_store_ref() {
        let mut pinned = oid(1);
        let mut attempts = 0usize;
        let mut wait_calls = 0usize;

        let res: Result<Phase2PrepareOutcome<()>, PublishMergeError> =
            prepare_phase2_ref_transaction(
                "refs/heads/main",
                &mut pinned,
                |_| {
                    attempts += 1;
                    Err(RefTxError::Locked {
                        name: "refs/heads/main".to_string(),
                        detail: "dest locked".to_string(),
                    })
                },
                |_, _| panic!("verify_unchanged must not run for dest lock"),
                || {
                    wait_calls += 1;
                    true
                },
            );

        assert_eq!(attempts, 1);
        assert_eq!(wait_calls, 0);
        match res {
            Err(PublishMergeError::Other(msg)) => {
                assert!(
                    msg.contains("refs/heads/main") && msg.contains("dest locked"),
                    "{msg}"
                );
            }
            _ => panic!("expected PublishMergeError::Other for non-store ref lock"),
        }
    }

    #[test]
    fn phase2_prepare_fails_closed_after_lock_when_external_commit_modifies_task() {
        let mut pinned = oid(1);
        let mut scripted: VecDeque<Result<(), RefTxError>> = VecDeque::from([
            Err(RefTxError::Locked {
                name: STORE_BRANCH.to_string(),
                detail: "external git commit".to_string(),
            }),
            Err(RefTxError::Changed {
                name: STORE_BRANCH.to_string(),
                expected: Some(oid(1)),
                actual: oid(3).to_string(),
            }),
        ]);
        let mut wait_calls = 0usize;

        let res = prepare_phase2_ref_transaction(
            "refs/heads/main",
            &mut pinned,
            |_| scripted.pop_front().expect("scripted prepare result"),
            |_, err_msg| Err(PublishMergeError::StaleMetadata(err_msg)),
            || {
                wait_calls += 1;
                true
            },
        );

        assert_eq!(wait_calls, 1);
        assert_eq!(pinned, oid(1));
        match res {
            Err(PublishMergeError::StaleMetadata(msg)) => {
                assert!(
                    msg.contains(STORE_BRANCH) && msg.contains("changed"),
                    "{msg}"
                );
            }
            _ => panic!("expected PublishMergeError::StaleMetadata on conflicting external commit"),
        }
    }

    fn init_merge_setup_fixture() -> (
        tempfile::TempDir,
        OpenedRepository,
        DiscoveryEnv,
        gix::ObjectId,
        ActorSignature,
    ) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        let run = |args: &[&str]| -> String {
            crate::test_git::run_git(&repo_dir, args).trim().to_owned()
        };
        run(&["init", "-b", "main"]);
        fs::write(repo_dir.join("file.txt"), b"hello\n").unwrap();
        run(&["add", "file.txt"]);
        run(&["commit", "-m", "initial"]);
        let tip = gix::ObjectId::from_hex(run(&["rev-parse", "HEAD"]).as_bytes()).unwrap();
        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let committer = ActorSignature {
            name: "Tester".to_string(),
            email: "tester@example.invalid".to_string(),
            unix_seconds: 1_700_000_000,
            offset_minutes: 0,
        };
        (tmp, opened, env, tip, committer)
    }

    #[test]
    fn merge_setup_error_preserves_preexisting_directory_and_symlink_collisions() {
        use std::os::unix::fs::symlink;

        let (tmp, opened, env, tip, committer) = init_merge_setup_fixture();
        let worktrees_dir = opened.common_dir.join("worktrees");
        fs::create_dir_all(&worktrees_dir).unwrap();

        // 1. Preexisting real admin registration directory at `<int_name>` is preserved.
        let existing_admin = worktrees_dir.join("existing-admin");
        fs::create_dir(&existing_admin).unwrap();
        fs::write(existing_admin.join("sentinel.txt"), b"keep-existing\n").unwrap();

        let int_parent1 = create_private_temp_dir(tmp.path(), "int-1-").unwrap();
        let err1 = setup_integration_worktree_with_hooks(
            &opened,
            &env,
            &int_parent1,
            "existing-admin",
            tip,
            &committer,
            &opened.effective_records,
            &WorktreeSetupHooks::default(),
        )
        .expect_err("collision must fail setup");
        assert!(matches!(err1, PublishMergeError::Other(ref m) if m.contains("already exists")));
        assert!(
            !int_parent1.exists(),
            "owned temp parent should be cleaned up"
        );
        assert_eq!(
            fs::read(existing_admin.join("sentinel.txt")).unwrap(),
            b"keep-existing\n",
            "preexisting admin registration must never be deleted on setup failure"
        );

        // 2. Preexisting symlink at `<int_name>` and its target are preserved.
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"outside-data\n").unwrap();
        let symlink_admin = worktrees_dir.join("symlink-admin");
        symlink(&outside, &symlink_admin).unwrap();

        let int_parent2 = create_private_temp_dir(tmp.path(), "int-2-").unwrap();
        let err2 = setup_integration_worktree_with_hooks(
            &opened,
            &env,
            &int_parent2,
            "symlink-admin",
            tip,
            &committer,
            &opened.effective_records,
            &WorktreeSetupHooks::default(),
        )
        .expect_err("symlink collision must fail setup");
        assert!(matches!(err2, PublishMergeError::Other(ref m) if m.contains("already exists")));
        assert!(!int_parent2.exists());
        assert!(
            fs::symlink_metadata(&symlink_admin)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read(outside.join("keep.txt")).unwrap(),
            b"outside-data\n"
        );

        // 3. Preflight failure (invalid target commit) before ownership also preserves existing admin.
        let int_parent3 = create_private_temp_dir(tmp.path(), "int-3-").unwrap();
        let err3 = setup_integration_worktree_with_hooks(
            &opened,
            &env,
            &int_parent3,
            "existing-admin",
            oid(0xaa),
            &committer,
            &opened.effective_records,
            &WorktreeSetupHooks::default(),
        )
        .expect_err("invalid commit must fail setup");
        assert!(matches!(err3, PublishMergeError::Other(_)));
        assert!(!int_parent3.exists());
        assert_eq!(
            fs::read(existing_admin.join("sentinel.txt")).unwrap(),
            b"keep-existing\n"
        );
    }

    #[test]
    fn merge_setup_error_removes_owned_admin_and_preserves_replaced_or_locked_admin() {
        use std::os::unix::fs::symlink;

        let (tmp, opened, env, tip, committer) = init_merge_setup_fixture();
        let worktrees_dir = opened.common_dir.join("worktrees");

        // 1. Post-creation failure with unchanged owned admin cleans up BOTH admin and tempdir.
        let int_parent1 = create_private_temp_dir(tmp.path(), "int-owned-").unwrap();
        let fail_materialize = || Err("simulated post-create failure".to_string());
        let err1 = setup_integration_worktree_with_hooks(
            &opened,
            &env,
            &int_parent1,
            "owned-cleanup",
            tip,
            &committer,
            &opened.effective_records,
            &WorktreeSetupHooks {
                before_materialize: Some(&fail_materialize),
                ..WorktreeSetupHooks::default()
            },
        )
        .expect_err("hook failure must abort setup");
        assert!(
            matches!(err1, PublishMergeError::Other(ref m) if m.contains("simulated post-create failure"))
        );
        assert!(!int_parent1.exists());
        assert!(
            !worktrees_dir.join("owned-cleanup").exists(),
            "owned admin registration with matching identity should be cleaned up"
        );

        // 2. Post-creation failure when admin dir was replaced by another directory preserves replacement.
        let int_parent2 = create_private_temp_dir(tmp.path(), "int-replaced-").unwrap();
        let admin2 = worktrees_dir.join("replaced-admin");
        let moved2 = tmp.path().join("moved-admin2");
        let swap_admin_dir = || {
            fs::rename(&admin2, &moved2).map_err(|e| e.to_string())?;
            fs::create_dir(&admin2).map_err(|e| e.to_string())?;
            fs::write(admin2.join("replacement.txt"), b"new-owner\n").map_err(|e| e.to_string())
        };
        let err2 = setup_integration_worktree_with_hooks(
            &opened,
            &env,
            &int_parent2,
            "replaced-admin",
            tip,
            &committer,
            &opened.effective_records,
            &WorktreeSetupHooks {
                before_materialize: Some(&swap_admin_dir),
                ..WorktreeSetupHooks::default()
            },
        )
        .expect_err("swapped admin must fail final verification");
        assert!(matches!(err2, PublishMergeError::Other(_)));
        assert!(!int_parent2.exists());
        assert_eq!(
            fs::read(admin2.join("replacement.txt")).unwrap(),
            b"new-owner\n",
            "replacement admin registration must be preserved"
        );
        // Materialization and index stayed pinned to our original moved inode!
        assert!(moved2.join("HEAD").is_file());
        assert!(moved2.join("index").is_file());
        assert!(!admin2.join("index").exists());

        // 3. Post-creation failure when admin dir was replaced by a symlink preserves symlink & target.
        let int_parent3 = create_private_temp_dir(tmp.path(), "int-sym-").unwrap();
        let admin3 = worktrees_dir.join("sym-replaced-admin");
        let moved3 = tmp.path().join("moved-admin3");
        let outside = tmp.path().join("outside-sym");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep-outside\n").unwrap();
        let swap_admin_symlink = || {
            fs::rename(&admin3, &moved3).map_err(|e| e.to_string())?;
            symlink(&outside, &admin3).map_err(|e| e.to_string())
        };
        let err3 = setup_integration_worktree_with_hooks(
            &opened,
            &env,
            &int_parent3,
            "sym-replaced-admin",
            tip,
            &committer,
            &opened.effective_records,
            &WorktreeSetupHooks {
                before_materialize: Some(&swap_admin_symlink),
                ..WorktreeSetupHooks::default()
            },
        )
        .expect_err("symlinked admin swap must fail final verification");
        assert!(matches!(err3, PublishMergeError::Other(_)));
        assert!(!int_parent3.exists());
        assert!(
            fs::symlink_metadata(&admin3)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read(outside.join("keep.txt")).unwrap(),
            b"keep-outside\n"
        );
        assert!(
            !outside.join("index").exists(),
            "index must never be written into swapped symlink target"
        );
        assert!(moved3.join("index").is_file());

        // 4. Post-creation failure when admin dir was locked preserves the locked registration.
        let int_parent4 = create_private_temp_dir(tmp.path(), "int-locked-").unwrap();
        let admin4 = worktrees_dir.join("locked-admin");
        let lock_and_fail = || {
            fs::write(admin4.join("locked"), b"busy\n").map_err(|e| e.to_string())?;
            Err("fail after lock".to_string())
        };
        let err4 = setup_integration_worktree_with_hooks(
            &opened,
            &env,
            &int_parent4,
            "locked-admin",
            tip,
            &committer,
            &opened.effective_records,
            &WorktreeSetupHooks {
                before_final_verify: Some(&lock_and_fail),
                ..WorktreeSetupHooks::default()
            },
        )
        .expect_err("hook failure must abort setup");
        assert!(matches!(err4, PublishMergeError::Other(_)));
        assert!(!int_parent4.exists());
        assert!(
            admin4.join("locked").is_file(),
            "locked admin registration must be preserved by shared removal boundary"
        );
    }

    fn init_merge_commit_fixture() -> (
        tempfile::TempDir,
        PathBuf,
        OpenedRepository,
        DiscoveryEnv,
        gix::ObjectId,
        gix::ObjectId,
        SignatureEnv,
    ) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        let run = |args: &[&str]| -> String {
            crate::test_git::run_git(&repo_dir, args).trim().to_owned()
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.name", "Tester"]);
        run(&["config", "user.email", "tester@example.invalid"]);
        fs::write(repo_dir.join("base.txt"), b"base\n").unwrap();
        run(&["add", "base.txt"]);
        run(&["commit", "-m", "base"]);

        run(&["checkout", "-b", "task/demo"]);
        fs::write(repo_dir.join("task.txt"), b"task-change\n").unwrap();
        run(&["add", "task.txt"]);
        run(&["commit", "-m", "task commit"]);
        let source_tip = gix::ObjectId::from_hex(run(&["rev-parse", "HEAD"]).as_bytes()).unwrap();

        run(&["checkout", "main"]);
        fs::write(repo_dir.join("main.txt"), b"main-change\n").unwrap();
        run(&["add", "main.txt"]);
        run(&["commit", "-m", "main commit"]);
        let dest_tip = gix::ObjectId::from_hex(run(&["rev-parse", "HEAD"]).as_bytes()).unwrap();

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let sig_env = SignatureEnv {
            author_name: Some("Tester".to_string()),
            author_email: Some("tester@example.invalid".to_string()),
            committer_name: Some("Tester".to_string()),
            committer_email: Some("tester@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        (tmp, repo_dir, opened, env, dest_tip, source_tip, sig_env)
    }

    fn plain_presentation() -> Presentation {
        Presentation::new(false, Some("1"), None, 80)
    }

    fn copy_dir_recursive(src: &Path, dst: &Path) {
        fs::create_dir(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let from = entry.path();
            let to = dst.join(entry.file_name());
            let meta = fs::symlink_metadata(&from).unwrap();
            if meta.file_type().is_dir() {
                copy_dir_recursive(&from, &to);
            } else {
                fs::copy(&from, &to).unwrap();
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn merge_setup_creation_to_first_pin_preserves_swapped_admin_on_primary_and_fallback_paths() {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};

        let (tmp, opened, env, tip, committer) = init_merge_setup_fixture();
        let worktrees_dir = opened.common_dir.join("worktrees");

        // 1. Primary staged `renameat_noreplace` path: swapping admin right after creation
        //    must fail setup and preserve the replacement (cleanup sees original inode mismatch).
        let int_parent1 = create_private_temp_dir(tmp.path(), "int-pin-primary-").unwrap();
        let admin1 = worktrees_dir.join("pin-primary");
        let moved1 = tmp.path().join("moved-pin-primary");
        let swap_primary = || {
            fs::rename(&admin1, &moved1).map_err(|e| e.to_string())?;
            fs::create_dir(&admin1).map_err(|e| e.to_string())?;
            fs::write(admin1.join("other.txt"), b"keep-primary\n").map_err(|e| e.to_string())
        };
        let err1 = setup_integration_worktree_with_hooks(
            &opened,
            &env,
            &int_parent1,
            "pin-primary",
            tip,
            &committer,
            &opened.effective_records,
            &WorktreeSetupHooks {
                after_admin_create_before_pin: Some(&swap_primary),
                ..WorktreeSetupHooks::default()
            },
        )
        .expect_err("post-create swap must fail setup");
        assert!(matches!(err1, PublishMergeError::Other(ref m) if m.contains("identity changed")));
        assert!(!int_parent1.exists());
        assert_eq!(
            fs::read(admin1.join("other.txt")).unwrap(),
            b"keep-primary\n"
        );
        assert!(!admin1.join("HEAD").exists());

        // 2. Fallback `mkdirat` path (when `renameat_noreplace` returns ENOTSUP): uncertain
        //    creation ownership retains the admin dir on error so a swapped dir is never deleted.
        let _guard = install(PublishTestHooks {
            renameat_noreplace: Some(Box::new(|old_dir, old_name, new_dir, new_name| {
                if new_name != c"index" {
                    return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
                }
                crate::sys::renameat_noreplace(&old_dir, old_name, &new_dir, new_name)
            })),
            ..Default::default()
        });
        let int_parent2 = create_private_temp_dir(tmp.path(), "int-pin-fb-").unwrap();
        let admin2 = worktrees_dir.join("pin-fallback");
        let moved2 = tmp.path().join("moved-pin-fallback");
        let swap_empty_then_fail = || {
            fs::rename(&admin2, &moved2).map_err(|e| e.to_string())?;
            fs::create_dir(&admin2).map_err(|e| e.to_string())
        };
        let fail_later = || Err("post-fallback-error".to_string());
        let err2 = setup_integration_worktree_with_hooks(
            &opened,
            &env,
            &int_parent2,
            "pin-fallback",
            tip,
            &committer,
            &opened.effective_records,
            &WorktreeSetupHooks {
                after_admin_create_before_pin: Some(&swap_empty_then_fail),
                before_materialize: Some(&fail_later),
                ..WorktreeSetupHooks::default()
            },
        )
        .expect_err("fallback error must abort setup");
        assert!(
            matches!(err2, PublishMergeError::Other(ref m) if m.contains("post-fallback-error"))
        );
        assert!(!int_parent2.exists());
        assert!(
            admin2.is_dir(),
            "uncertain fallback admin registration must be retained on error"
        );
    }

    #[test]
    fn build_merge_commit_accepts_setup_identities_with_frozen_destination_config_and_removes_scratch()
     {
        use std::cell::RefCell;

        let (tmp, repo_dir, _opened_initial, env, dest_tip, source_tip, sig_env) =
            init_merge_commit_fixture();

        // Add a broken scratch-only `includeIf.gitdir` that would fail ordinary discovery
        // if the frozen destination config override were not preserved.
        let bad_include = tmp.path().join("scratch-fifo.cfg");
        crate::test_common::make_fifo(&bad_include);
        let cfg_path = repo_dir.join(".git/config");
        let mut cfg = fs::read_to_string(&cfg_path).unwrap();
        cfg.push_str(&format!(
            "\n[includeIf \"gitdir:worktrees/tasks-integrate-*/\"]\n\tpath = {}\n",
            bad_include.display()
        ));
        fs::write(&cfg_path, cfg).unwrap();

        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let observed: RefCell<Option<CreatedIntegrationWorktree>> = RefCell::new(None);
        let record_created = |created: &CreatedIntegrationWorktree| -> Result<(), String> {
            *observed.borrow_mut() = Some(created.clone());
            Ok(())
        };

        let mut err_buf = Vec::new();
        let commit_id = build_merge_commit_with_hooks(
            &opened,
            &env,
            &opened.effective_records,
            &repo_dir,
            &crate::signing::SigningPolicy::default(),
            "task/demo",
            source_tip,
            dest_tip,
            "TASKS-569",
            "Preserve setup ownership",
            &sig_env,
            &mut err_buf,
            plain_presentation(),
            &PathFormatter::default(),
            &IntegrationWorktreeHooks {
                after_setup_before_open: Some(&record_created),
                ..IntegrationWorktreeHooks::default()
            },
        )
        .unwrap_or_else(|e| match e {
            PublishMergeError::Other(m) | PublishMergeError::StaleMetadata(m) => {
                panic!("unexpected merge error: {m}")
            }
            PublishMergeError::Conflict { where_str } => panic!("unexpected conflict: {where_str}"),
        });

        assert!(
            err_buf.is_empty(),
            "expected clean scratch removal without warnings, got: {}",
            String::from_utf8_lossy(&err_buf)
        );
        let commit = opened.repo.find_commit(commit_id).unwrap();
        assert_eq!(commit.parent_ids().count(), 2);

        let created = observed.into_inner().expect("setup hook must run");
        assert!(!created.work_dir.exists());
        assert!(!created.identity.admin.canonical_path.exists());
        assert!(!created.int_parent_id.canonical_path.exists());
    }

    #[test]
    fn build_merge_commit_rejects_changed_checkout_identity_before_open_and_preserves_replacement()
    {
        use std::cell::RefCell;

        let (tmp, repo_dir, _opened0, env, dest_tip, source_tip, sig_env) =
            init_merge_commit_fixture();

        // Install a `pre-merge-commit` hook that writes a canary if mutation/hooks ever run.
        let hooks_dir = tmp.path().join("hooks");
        fs::create_dir(&hooks_dir).unwrap();
        let canary = tmp.path().join("hook-ran.canary");
        crate::test_common::write_executable(
            &hooks_dir.join("pre-merge-commit"),
            &format!("#!/bin/sh\necho ran > '{}'\n", canary.display()),
        );
        crate::test_git::run_git(
            &repo_dir,
            &["config", "core.hooksPath", &hooks_dir.display().to_string()],
        );
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        let observed: RefCell<Option<CreatedIntegrationWorktree>> = RefCell::new(None);
        let moved_checkout = tmp.path().join("moved-orig-checkout");
        let swap_checkout = |created: &CreatedIntegrationWorktree| -> Result<(), String> {
            *observed.borrow_mut() = Some(created.clone());
            fs::rename(&created.work_dir, &moved_checkout).map_err(|e| e.to_string())?;
            copy_dir_recursive(&moved_checkout, &created.work_dir);
            Ok(())
        };

        let mut err_buf = Vec::new();
        let res = build_merge_commit_with_hooks(
            &opened,
            &env,
            &opened.effective_records,
            &repo_dir,
            &crate::signing::SigningPolicy::default(),
            "task/demo",
            source_tip,
            dest_tip,
            "TASKS-569",
            "Swapped checkout",
            &sig_env,
            &mut err_buf,
            plain_presentation(),
            &PathFormatter::default(),
            &IntegrationWorktreeHooks {
                after_setup_before_open: Some(&swap_checkout),
                ..IntegrationWorktreeHooks::default()
            },
        );
        match res {
            Err(PublishMergeError::Other(msg)) => {
                assert!(msg.contains("worktree directory identity changed"), "{msg}");
            }
            _ => panic!("expected checkout identity mismatch error"),
        }

        assert!(
            !canary.exists(),
            "hook must not run when admission rejects identity"
        );
        let created = observed.into_inner().unwrap();
        let stderr = String::from_utf8_lossy(&err_buf);
        assert!(
            stderr.contains("Kept temporary merge checkout"),
            "expected preserved-checkout notice, got: {stderr}"
        );
        assert!(created.work_dir.join("base.txt").is_file());
        assert!(
            !created.work_dir.join("task.txt").exists(),
            "replacement checkout must not be mutated"
        );
        assert!(created.identity.admin.canonical_path.join("HEAD").is_file());
        assert!(
            !created
                .identity
                .admin
                .canonical_path
                .join("MERGE_HEAD")
                .exists(),
            "admin dir must not receive merge state"
        );
        assert!(created.int_parent_id.canonical_path.is_dir());

        // Cleanup retained dirs created under `/tmp` by the test.
        let _ = fs::remove_dir_all(&created.int_parent_id.canonical_path);
        let _ = fs::remove_dir_all(&created.identity.admin.canonical_path);
    }

    #[test]
    fn build_merge_commit_rejects_changed_admin_identity_before_open_and_preserves_replacement() {
        use std::cell::RefCell;

        let (tmp, repo_dir, _opened0, env, dest_tip, source_tip, sig_env) =
            init_merge_commit_fixture();

        let hooks_dir = tmp.path().join("hooks");
        fs::create_dir(&hooks_dir).unwrap();
        let canary = tmp.path().join("hook-ran.canary");
        crate::test_common::write_executable(
            &hooks_dir.join("pre-merge-commit"),
            &format!("#!/bin/sh\necho ran > '{}'\n", canary.display()),
        );
        crate::test_git::run_git(
            &repo_dir,
            &["config", "core.hooksPath", &hooks_dir.display().to_string()],
        );
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        let observed: RefCell<Option<CreatedIntegrationWorktree>> = RefCell::new(None);
        let moved_admin = tmp.path().join("moved-orig-admin");
        let swap_admin = |created: &CreatedIntegrationWorktree| -> Result<(), String> {
            *observed.borrow_mut() = Some(created.clone());
            fs::rename(&created.identity.admin.canonical_path, &moved_admin)
                .map_err(|e| e.to_string())?;
            copy_dir_recursive(&moved_admin, &created.identity.admin.canonical_path);
            Ok(())
        };

        let mut err_buf = Vec::new();
        let res = build_merge_commit_with_hooks(
            &opened,
            &env,
            &opened.effective_records,
            &repo_dir,
            &crate::signing::SigningPolicy::default(),
            "task/demo",
            source_tip,
            dest_tip,
            "TASKS-569",
            "Swapped admin",
            &sig_env,
            &mut err_buf,
            plain_presentation(),
            &PathFormatter::default(),
            &IntegrationWorktreeHooks {
                after_setup_before_open: Some(&swap_admin),
                ..IntegrationWorktreeHooks::default()
            },
        );
        match res {
            Err(PublishMergeError::Other(msg)) => {
                assert!(
                    msg.contains("worktree admin directory identity changed"),
                    "{msg}"
                );
            }
            _ => panic!("expected admin identity mismatch error"),
        }

        assert!(
            !canary.exists(),
            "hook must not run when admission rejects admin identity"
        );
        let created = observed.into_inner().unwrap();
        let stderr = String::from_utf8_lossy(&err_buf);
        assert!(
            stderr.contains("Kept temporary merge checkout"),
            "expected preserved-checkout notice, got: {stderr}"
        );
        assert!(created.work_dir.join("base.txt").is_file());
        assert!(!created.work_dir.join("task.txt").exists());
        assert!(created.identity.admin.canonical_path.join("HEAD").is_file());
        assert!(
            !created
                .identity
                .admin
                .canonical_path
                .join("MERGE_HEAD")
                .exists()
        );
        assert!(created.int_parent_id.canonical_path.is_dir());

        let _ = fs::remove_dir_all(&created.int_parent_id.canonical_path);
        let _ = fs::remove_dir_all(&created.identity.admin.canonical_path);
    }

    #[test]
    fn build_merge_commit_rejects_swap_during_open_and_preserves_replacement() {
        use std::cell::RefCell;

        let (tmp, repo_dir, opened, env, dest_tip, source_tip, sig_env) =
            init_merge_commit_fixture();

        let observed: RefCell<Option<CreatedIntegrationWorktree>> = RefCell::new(None);
        let record_created = |created: &CreatedIntegrationWorktree| -> Result<(), String> {
            *observed.borrow_mut() = Some(created.clone());
            Ok(())
        };
        let moved_checkout = tmp.path().join("moved-during-open");
        let swap_during_open = |start: &Path, _raw_git_dir: &Path| -> Result<(), String> {
            fs::rename(start, &moved_checkout).map_err(|e| e.to_string())?;
            copy_dir_recursive(&moved_checkout, start);
            Ok(())
        };

        let mut err_buf = Vec::new();
        let res = build_merge_commit_with_hooks(
            &opened,
            &env,
            &opened.effective_records,
            &repo_dir,
            &crate::signing::SigningPolicy::default(),
            "task/demo",
            source_tip,
            dest_tip,
            "TASKS-569",
            "Swapped during open",
            &sig_env,
            &mut err_buf,
            plain_presentation(),
            &PathFormatter::default(),
            &IntegrationWorktreeHooks {
                after_setup_before_open: Some(&record_created),
                open: OpenHooks {
                    before_open: Some(&swap_during_open),
                    owner_check: None,
                },
                ..IntegrationWorktreeHooks::default()
            },
        );
        assert!(
            matches!(res, Err(PublishMergeError::Other(_))),
            "expected error on during-open swap"
        );

        let created = observed.into_inner().unwrap();
        let stderr = String::from_utf8_lossy(&err_buf);
        assert!(
            stderr.contains("Kept temporary merge checkout"),
            "expected preserved-checkout notice, got: {stderr}"
        );
        assert!(created.work_dir.join("base.txt").is_file());
        assert!(!created.work_dir.join("task.txt").exists());
        assert!(created.identity.admin.canonical_path.join("HEAD").is_file());
        assert!(created.int_parent_id.canonical_path.is_dir());

        let _ = fs::remove_dir_all(&created.int_parent_id.canonical_path);
        let _ = fs::remove_dir_all(&created.identity.admin.canonical_path);
    }

    #[test]
    fn build_merge_commit_preserves_replacement_checkout_or_admin_on_pre_remove_mismatch() {
        use std::cell::RefCell;

        // 1. Pre-remove checkout identity swap preserves replacement checkout, admin, and tempdir.
        {
            let (tmp, repo_dir, opened, env, dest_tip, source_tip, sig_env) =
                init_merge_commit_fixture();
            let observed: RefCell<Option<CreatedIntegrationWorktree>> = RefCell::new(None);
            let moved_checkout = tmp.path().join("moved-pre-remove-checkout");
            let swap_checkout = |created: &CreatedIntegrationWorktree| -> Result<(), String> {
                *observed.borrow_mut() = Some(created.clone());
                fs::rename(&created.work_dir, &moved_checkout).map_err(|e| e.to_string())?;
                copy_dir_recursive(&moved_checkout, &created.work_dir);
                Ok(())
            };

            let mut err_buf = Vec::new();
            let _commit_id = build_merge_commit_with_hooks(
                &opened,
                &env,
                &opened.effective_records,
                &repo_dir,
                &crate::signing::SigningPolicy::default(),
                "task/demo",
                source_tip,
                dest_tip,
                "TASKS-569",
                "Pre-remove checkout swap",
                &sig_env,
                &mut err_buf,
                plain_presentation(),
                &PathFormatter::default(),
                &IntegrationWorktreeHooks {
                    before_remove: Some(&swap_checkout),
                    ..IntegrationWorktreeHooks::default()
                },
            )
            .unwrap_or_else(|_| panic!("merge commit itself succeeded before pre-remove swap"));

            let created = observed.into_inner().unwrap();
            let stderr = String::from_utf8_lossy(&err_buf);
            assert!(
                stderr.contains("Kept temporary merge checkout")
                    && stderr.contains("worktree directory identity changed"),
                "expected checkout mismatch preservation notice, got: {stderr}"
            );
            assert!(created.work_dir.join("base.txt").is_file());
            assert!(created.identity.admin.canonical_path.join("HEAD").is_file());
            assert!(created.int_parent_id.canonical_path.is_dir());

            let _ = fs::remove_dir_all(&created.int_parent_id.canonical_path);
            let _ = fs::remove_dir_all(&created.identity.admin.canonical_path);
        }

        // 2. Pre-remove admin identity swap preserves checkout, replacement admin, and tempdir.
        {
            let (tmp, repo_dir, opened, env, dest_tip, source_tip, sig_env) =
                init_merge_commit_fixture();
            let observed: RefCell<Option<CreatedIntegrationWorktree>> = RefCell::new(None);
            let moved_admin = tmp.path().join("moved-pre-remove-admin");
            let swap_admin = |created: &CreatedIntegrationWorktree| -> Result<(), String> {
                *observed.borrow_mut() = Some(created.clone());
                fs::rename(&created.identity.admin.canonical_path, &moved_admin)
                    .map_err(|e| e.to_string())?;
                copy_dir_recursive(&moved_admin, &created.identity.admin.canonical_path);
                Ok(())
            };

            let mut err_buf = Vec::new();
            let _commit_id = build_merge_commit_with_hooks(
                &opened,
                &env,
                &opened.effective_records,
                &repo_dir,
                &crate::signing::SigningPolicy::default(),
                "task/demo",
                source_tip,
                dest_tip,
                "TASKS-569",
                "Pre-remove admin swap",
                &sig_env,
                &mut err_buf,
                plain_presentation(),
                &PathFormatter::default(),
                &IntegrationWorktreeHooks {
                    before_remove: Some(&swap_admin),
                    ..IntegrationWorktreeHooks::default()
                },
            )
            .unwrap_or_else(|_| panic!("merge commit itself succeeded before pre-remove swap"));

            let created = observed.into_inner().unwrap();
            let stderr = String::from_utf8_lossy(&err_buf);
            assert!(
                stderr.contains("Kept temporary merge checkout")
                    && stderr.contains("worktree admin directory identity changed"),
                "expected admin mismatch preservation notice, got: {stderr}"
            );
            assert!(created.work_dir.join("base.txt").is_file());
            assert!(created.identity.admin.canonical_path.join("HEAD").is_file());
            assert!(created.int_parent_id.canonical_path.is_dir());

            let _ = fs::remove_dir_all(&created.int_parent_id.canonical_path);
            let _ = fs::remove_dir_all(&created.identity.admin.canonical_path);
        }
    }
}
