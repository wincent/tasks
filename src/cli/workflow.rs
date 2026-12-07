use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::config::UserConfig;
use crate::discovery::{
    DiscoveryEnv, OpenHooks, OpenedRepository, expand_config_path, lexically_clean,
    open_fail_closed, parse_git_bool,
};
use crate::inspect::{
    ExpectedWorktreePaths, HeadInfo, IndexAudit, STATUS_INDEX_DELETED, STATUS_INDEX_MODIFIED,
    STATUS_INDEX_NEW, STATUS_INDEX_TYPECHANGE, check_no_nested_git_repos, describe_changes,
    index_matches_commit, read_head, reference_exact, references_with_prefix,
    remove_worktree_with_cwd, require_idle, status_and_index_audit, write_index_tree,
};
use crate::process::{
    GroupPipedOutcome, InteractiveOutcome, RunResult, WatchSignals, format_failure, run_captured,
    run_group_piped_stdout, run_interactive_detailed_with_files, run_interactive_stdout_to_stderr,
    signal_name, split_words, wait_child_nowait,
};
use crate::query::{format_utc_rfc3339_nano, parse_rfc3339_system_time};
use crate::safe_fs::{
    SafeFsError, create_private_temp_dir, open_regular_file, open_regular_truncate,
    read_bounded_regular_file, write_private_new_file,
};
use crate::signing::{parse_signing_policy, sign_payload, verify_merge_signature};
use crate::sparse_merge::{SparseMergeError, merge_clean_into_index};
use crate::state::{
    DurableBatch, LockError, LockProbeCache, StateLock, atomic_write, ensure_state_dir,
    probe_any_lock_held, probe_lock_held, repo_state_dir, validate_existing_state_dir,
};
use crate::store::{
    BRANCH as STORE_BRANCH, Task, TaskStore, format_id, has_merge_conflict, parse_number,
    parse_topic, resolve_task_destination, validate_destination_name,
};
use crate::tail::{ActivityTracker, SessionActivity, validate_header};
use crate::terminal::{self, Presentation, ProgramStatus};
use crate::transactions::{
    RefTransaction, SignatureEnv, branch_signatures, commit_buffer, evaluate_branch_config,
    extract_commit_signature, merge_would_keep_tree, resolve_signatures_from_records,
    write_signed_commit,
};
use crate::worktrees::{
    ActorSignature, add_attached_worktree, add_detached_worktree_with_committer, list_worktrees,
    primary_worktree_path,
};

pub fn checkout_use_lock_path(state_dir: &Path, id: &str) -> PathBuf {
    state_dir.join(format!("checkout-use-{}.lock", id.to_ascii_lowercase()))
}

pub fn task_branch_name(id: &str) -> String {
    format!("refs/heads/task/{}", id.to_ascii_lowercase())
}

/// Parse the task number from a task branch ref such as
/// `refs/heads/task/demo-1` or `refs/heads/task/demo-1-123456`, matching Go's
/// `taskBranchNumber`.
pub fn task_branch_number(prefix: &str, branch: &str) -> Option<usize> {
    let want_prefix = format!("refs/heads/task/{}-", prefix.to_ascii_lowercase());
    let rest = branch.strip_prefix(&want_prefix)?;
    let number_part = rest.split('-').next()?;
    let (pref_opt, num) = parse_number(number_part).ok()?;
    if pref_opt.is_some() {
        return None;
    }
    Some(num)
}

/// Check whether `branch` belongs to task `id` (either exact
/// `refs/heads/task/<id>` or collision-free `refs/heads/task/<id>-<suffix>`).
pub fn is_task_branch_for_id(branch: &str, id: &str) -> bool {
    let want = task_branch_name(id);
    branch == want
        || branch
            .strip_prefix(&want)
            .is_some_and(|rest| rest.starts_with('-'))
}

pub fn task_worktree_name(id: &str) -> String {
    id.to_ascii_lowercase()
}

/// Return `<parent(common_dir)>/.agent-worktrees`, matching Go's
/// `plannedWorktreeParent`.
pub fn planned_worktree_parent(opened: &OpenedRepository) -> PathBuf {
    let parent = opened
        .common_dir
        .parent()
        .unwrap_or(opened.common_dir.as_path());
    parent.join(".agent-worktrees")
}

/// Create `.agent-worktrees` with mode `0o755` if absent and verify via
/// `symlink_metadata` that it is a real directory and not a symlink, matching
/// Go's `ensureWorktreeParent`.
pub fn ensure_worktree_parent(parent: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::DirBuilderExt;
    let clean: PathBuf = parent.components().collect();
    match fs::DirBuilder::new().mode(0o755).create(&clean) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create worktree parent: {e}")),
    }
    let meta = fs::symlink_metadata(&clean)
        .map_err(|e| format!("inspect worktree parent {}: {e}", clean.display()))?;
    if meta.file_type().is_symlink() {
        return Err(".agent-worktrees must not be a symlink".to_string());
    }
    if !meta.file_type().is_dir() {
        return Err(".agent-worktrees must be a directory".to_string());
    }
    Ok(clean)
}

pub fn default_task_worktree_dir(opened: &OpenedRepository, id: &str) -> PathBuf {
    planned_worktree_parent(opened).join(id.to_ascii_lowercase())
}

fn random_u32_suffix() -> Result<u32, String> {
    let mut bytes = [0u8; 4];
    let mut f = fs::File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(&mut bytes)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(u32::from_le_bytes(bytes))
}

fn is_ancestor(
    opened: &OpenedRepository,
    candidate: gix::ObjectId,
    target: gix::ObjectId,
) -> Result<bool, String> {
    if candidate == target {
        return Ok(true);
    }
    match opened.repo.merge_base(target, candidate) {
        Ok(Some(mb)) => Ok(mb.detach() == candidate),
        Ok(None) => Ok(false),
        Err(e) => Err(format!("check branch ancestry: {e}")),
    }
}

fn retained_task_branches(
    opened: &OpenedRepository,
    id: &str,
) -> Result<Vec<(String, gix::ObjectId)>, String> {
    let refs = references_with_prefix(opened, "refs/heads/task/")?;
    let mut matches = Vec::new();
    for (branch, target) in refs {
        if !is_task_branch_for_id(&branch, id) {
            continue;
        }
        let Some(oid) = target.id else {
            continue;
        };
        matches.push((branch, oid));
    }
    Ok(matches)
}

fn retained_task_branch(
    opened: &OpenedRepository,
    id: &str,
    saved_branch: Option<&str>,
) -> Result<Option<(String, gix::ObjectId)>, String> {
    let matches = retained_task_branches(opened, id)?;
    if let Some(saved) = saved_branch {
        if let Some(found) = matches.iter().find(|(b, _)| b == saved) {
            return Ok(Some(found.clone()));
        }
    }
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        _ => Err(format!(
            "multiple {id} branches without a checkout; check out the intended branch and pass `--worktree PATH`"
        )),
    }
}

fn resolve_or_create_destination(
    opened: &OpenedRepository,
    state_dir: &Path,
    dest_topic: &str,
    default_target: &str,
    fresh: bool,
    sig_env: &SignatureEnv,
) -> Result<gix::ObjectId, String> {
    let dest_ref = format!("refs/heads/{dest_topic}");
    if let Ok(found) = reference_exact(opened, &dest_ref) {
        return found
            .id
            .ok_or_else(|| format!("target branch {dest_topic:?} must not be symbolic"));
    }

    if dest_topic == default_target {
        return Err(format!("target branch {dest_topic:?} does not exist"));
    }
    if !fresh {
        return Err(format!(
            "recorded topic {dest_topic:?} is missing; restore it before continuing"
        ));
    }

    // ADR-0009: Serialize deferred creation of a missing custom Topic: branch
    // under merge.lock, basing it on default_target_branch with both refs pinned.
    let merge_lock_path = state_dir.join("merge.lock");
    let _merge_lock =
        StateLock::acquire_with_timeout(&merge_lock_path, std::time::Duration::from_secs(30))
            .map_err(|e| e.to_string())?;

    if let Ok(found) = reference_exact(opened, &dest_ref) {
        return found
            .id
            .ok_or_else(|| format!("target branch {dest_topic:?} must not be symbolic"));
    }

    let default_ref = format!("refs/heads/{default_target}");
    let default_id = reference_exact(opened, &default_ref)
        .map_err(|_| format!("target branch {default_target:?} does not exist"))?
        .id
        .ok_or_else(|| format!("target branch {default_target:?} must not be symbolic"))?;

    let sigs = resolve_signatures_from_records(&opened.effective_records, sig_env)?;
    let mut expected = BTreeMap::new();
    expected.insert(default_ref, Some(default_id));
    expected.insert(dest_ref.clone(), None);
    let tx = RefTransaction::prepare(
        opened,
        Some(&dest_ref),
        Some(default_id),
        &expected,
        Some(sigs.committer),
        "create task topic",
    )
    .map_err(|e| format!("prepare local topic {dest_topic:?}: {e}"))?;
    tx.commit()
        .map_err(|e| format!("create local topic {dest_topic:?}: {e}"))?;
    Ok(default_id)
}

fn allocate_unique_task_branch(opened: &OpenedRepository, stem: &str) -> Result<String, String> {
    for _ in 0..64 {
        let suffix = random_u32_suffix()?;
        let candidate = format!("refs/heads/task/{stem}-{suffix}");
        if reference_exact(opened, &candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err(format!("failed to allocate unique task branch for {stem}"))
}

fn reserve_unique_checkout(
    opened: &OpenedRepository,
    parent: &Path,
    stem: &str,
    existing_branch: Option<&str>,
) -> Result<(String, PathBuf, String), String> {
    use std::os::unix::fs::DirBuilderExt;
    let worktrees_dir = opened.common_dir.join("worktrees");
    for _ in 0..64 {
        let suffix = random_u32_suffix()?;
        let name = format!("{stem}-{suffix}");
        let wt_path = parent.join(&name);
        match fs::DirBuilder::new().mode(0o700).create(&wt_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("reserve worktree directory: {e}")),
        }
        let wt_admin = worktrees_dir.join(&name);
        let admin_collision = match fs::symlink_metadata(&wt_admin) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                let _ = fs::remove_dir(&wt_path);
                return Err(format!(
                    "inspect worktree registration {}: {e}",
                    wt_admin.display()
                ));
            }
        };
        if admin_collision {
            let _ = fs::remove_dir(&wt_path);
            continue;
        }
        let branch = match existing_branch {
            Some(b) => b.to_owned(),
            None => {
                let candidate = format!("refs/heads/task/{name}");
                if reference_exact(opened, &candidate).is_ok() {
                    let _ = fs::remove_dir(&wt_path);
                    continue;
                }
                candidate
            }
        };
        // `add_attached_worktree` requires a nonexistent checkout destination.
        // Removing our own freshly-created empty reservation cannot discard
        // anyone else's content.
        fs::remove_dir(&wt_path)
            .map_err(|e| format!("release worktree reservation {}: {e}", wt_path.display()))?;
        return Ok((name, wt_path, branch));
    }
    Err(format!(
        "failed to allocate unique worktree directory under {}",
        parent.display()
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCheckout {
    /// Linked worktree registration name, or `None` for the primary checkout.
    pub name: Option<String>,
    /// Canonical working directory path.
    pub work_dir: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub head: HeadInfo,
    pub locked: bool,
    pub invalid_reason: Option<String>,
}

fn resolve_canonical_path(path: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn resolve_existing_prefix(path: &Path) -> PathBuf {
    let clean = lexically_clean(path);
    if let Ok(canon) = fs::canonicalize(&clean) {
        return canon;
    }
    let mut suffix = Vec::new();
    let mut cur = clean.as_path();
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Ok(mut canon) = fs::canonicalize(parent) {
            for comp in suffix.into_iter().rev() {
                canon.push(comp);
            }
            return canon;
        }
        cur = parent;
    }
    clean
}

fn list_all_checkouts(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
) -> Result<Vec<TaskCheckout>, String> {
    let trees = list_worktrees(opened)?;
    let mut result = Vec::with_capacity(trees.len() + 1);

    if opened.git_dir == opened.common_dir {
        if !opened.repo.is_bare() {
            if let Some(ref wd) = opened.work_dir {
                let head = read_head(opened)?;
                result.push(TaskCheckout {
                    name: None,
                    work_dir: wd.clone(),
                    git_dir: opened.git_dir.clone(),
                    common_dir: opened.common_dir.clone(),
                    head,
                    locked: false,
                    invalid_reason: None,
                });
            }
        }
    } else if let Some(primary_wd) = primary_worktree_path(opened) {
        let primary_open = open_fail_closed(&primary_wd, env, &OpenHooks::default())?;
        if !primary_open.repo.is_bare()
            && primary_open.common_dir == opened.common_dir
            && primary_open.git_dir == opened.common_dir
        {
            if let Some(ref wd) = primary_open.work_dir {
                let head = read_head(&primary_open)?;
                result.push(TaskCheckout {
                    name: None,
                    work_dir: wd.clone(),
                    git_dir: primary_open.git_dir,
                    common_dir: primary_open.common_dir,
                    head,
                    locked: false,
                    invalid_reason: None,
                });
            }
        }
    }

    for wt in trees {
        if let Some(reason) = wt.invalid_reason {
            result.push(TaskCheckout {
                name: Some(wt.name),
                work_dir: wt.path,
                git_dir: PathBuf::new(),
                common_dir: opened.common_dir.clone(),
                head: HeadInfo {
                    branch: None,
                    id: None,
                    unborn: false,
                },
                locked: wt.locked,
                invalid_reason: Some(reason),
            });
            continue;
        }
        let expected_git_dir =
            resolve_canonical_path(&opened.common_dir.join("worktrees").join(&wt.name))?;
        let wt_open = open_fail_closed(&wt.path, env, &OpenHooks::default())?;
        if wt_open.common_dir != opened.common_dir || wt_open.git_dir != expected_git_dir {
            return Err(format!(
                "worktree {} has invalid .git link (expected gitdir {})",
                wt.path.display(),
                expected_git_dir.display()
            ));
        }
        let head = read_head(&wt_open)?;
        let work_dir = wt_open.work_dir.unwrap_or(wt.path);
        result.push(TaskCheckout {
            name: Some(wt.name),
            work_dir,
            git_dir: wt_open.git_dir,
            common_dir: wt_open.common_dir,
            head,
            locked: wt.locked,
            invalid_reason: None,
        });
    }

    Ok(result)
}

/// Strictly resolve an explicitly passed `--worktree PATH` to a registered
/// linked worktree or primary checkout belonging to `opened.common_dir` that
/// is checked out to a branch for task `number`, matching Go's
/// `findSelectedCheckout`.
pub fn find_selected_checkout(
    opened: &OpenedRepository,
    cwd: &Path,
    env: &DiscoveryEnv,
    prefix: &str,
    number: usize,
    selected: &Path,
) -> Result<TaskCheckout, String> {
    if selected.as_os_str().is_empty() {
        return Err("--worktree requires a nonempty path".to_string());
    }
    let abs_selected = if selected.is_absolute() {
        selected.to_path_buf()
    } else {
        cwd.join(selected)
    };
    let selected_canon = resolve_canonical_path(&abs_selected)?;
    let id = format_id(prefix, number);

    for wt in list_worktrees(opened)? {
        if wt.invalid_reason.is_some() {
            continue;
        }
        let wt_canon = resolve_canonical_path(&wt.path)?;
        if wt_canon != selected_canon {
            continue;
        }
        let expected_git_dir =
            resolve_canonical_path(&opened.common_dir.join("worktrees").join(&wt.name))?;
        let wt_open = open_fail_closed(&wt.path, env, &OpenHooks::default())?;
        if wt_open.common_dir != opened.common_dir || wt_open.git_dir != expected_git_dir {
            return Err(format!(
                "worktree {} has invalid .git link (expected gitdir {})",
                wt.path.display(),
                expected_git_dir.display()
            ));
        }
        let head = read_head(&wt_open)?;
        let Some(ref open_wd) = wt_open.work_dir else {
            return Err(format!(
                "{} is not a registered {id} checkout",
                selected_canon.display()
            ));
        };
        let resolved = resolve_canonical_path(open_wd)?;
        if resolved != selected_canon {
            continue;
        }
        if head
            .branch
            .as_deref()
            .and_then(|b| task_branch_number(prefix, b))
            == Some(number)
        {
            return Ok(TaskCheckout {
                name: Some(wt.name),
                work_dir: resolved,
                git_dir: wt_open.git_dir,
                common_dir: wt_open.common_dir,
                head,
                locked: wt.locked,
                invalid_reason: None,
            });
        }
        return Err(format!(
            "{} is not a registered {id} checkout",
            selected_canon.display()
        ));
    }

    if opened.git_dir == opened.common_dir {
        if !opened.repo.is_bare() {
            if let Some(ref wd) = opened.work_dir {
                let primary_path = resolve_canonical_path(wd)?;
                if primary_path == selected_canon {
                    let head = read_head(opened)?;
                    if head
                        .branch
                        .as_deref()
                        .and_then(|b| task_branch_number(prefix, b))
                        == Some(number)
                    {
                        return Ok(TaskCheckout {
                            name: None,
                            work_dir: primary_path,
                            git_dir: opened.git_dir.clone(),
                            common_dir: opened.common_dir.clone(),
                            head,
                            locked: false,
                            invalid_reason: None,
                        });
                    }
                }
            }
        }
    } else if let Some(primary_wd) = primary_worktree_path(opened) {
        let primary_path = resolve_canonical_path(&primary_wd)?;
        if primary_path == selected_canon {
            let primary_open = open_fail_closed(&primary_wd, env, &OpenHooks::default())?;
            if !primary_open.repo.is_bare()
                && primary_open.common_dir == opened.common_dir
                && primary_open.git_dir == opened.common_dir
            {
                let head = read_head(&primary_open)?;
                if head
                    .branch
                    .as_deref()
                    .and_then(|b| task_branch_number(prefix, b))
                    == Some(number)
                {
                    return Ok(TaskCheckout {
                        name: None,
                        work_dir: primary_path,
                        git_dir: primary_open.git_dir,
                        common_dir: primary_open.common_dir,
                        head,
                        locked: false,
                        invalid_reason: None,
                    });
                }
            }
        }
    }

    Err(format!(
        "{} is not a registered {id} checkout",
        selected_canon.display()
    ))
}

/// Resolve the checkout for task `number` (matching Go's `findCheckout`):
/// - When `selected` is `Some`, delegates to `find_selected_checkout`.
/// - Otherwise inspects primary + linked checkouts (propagating errors),
///   prefers the caller's checkout, fails closed when a saved checkout in
///   `claim-<N>.json` became invalid or switched off the task branch, uses
///   `saved` to disambiguate multiple checkouts, and errors if >1 remain.
pub fn find_checkout(
    opened: &OpenedRepository,
    cwd: &Path,
    env: &DiscoveryEnv,
    prefix: &str,
    number: usize,
    selected: Option<&Path>,
    saved: Option<&TaskSessionRecord>,
) -> Result<Option<TaskCheckout>, String> {
    if let Some(sel) = selected {
        return find_selected_checkout(opened, cwd, env, prefix, number, sel).map(Some);
    }
    let entries = list_all_checkouts(opened, env)?;
    let caller_wd = opened
        .work_dir
        .as_deref()
        .map(resolve_canonical_path)
        .transpose()?;
    let id = format_id(prefix, number);

    let mut matches: Vec<TaskCheckout> = Vec::new();
    let mut mismatched: Option<String> = None;

    for mut entry in entries {
        if let Some(ref reason) = entry.invalid_reason {
            if let Some(s) = saved {
                let wt_clean = lexically_clean(&entry.work_dir);
                let saved_clean = lexically_clean(Path::new(&s.worktree));
                let same = wt_clean == saved_clean
                    || resolve_existing_prefix(&entry.work_dir)
                        == resolve_existing_prefix(Path::new(&s.worktree));
                if same {
                    mismatched = Some(format!(
                        "saved checkout {} is invalid: {reason}",
                        entry.work_dir.display()
                    ));
                }
            }
            continue;
        }
        let path = resolve_canonical_path(&entry.work_dir)?;
        if entry
            .head
            .branch
            .as_deref()
            .and_then(|b| task_branch_number(prefix, b))
            != Some(number)
        {
            if let Some(s) = saved {
                if path == Path::new(&s.worktree)
                    && entry.head.id.is_some()
                    && (!s.branch.is_empty() || entry.head.branch.is_none())
                {
                    mismatched = Some(format!(
                        "saved checkout {} is no longer on a {id} branch",
                        path.display()
                    ));
                }
            }
            continue;
        }
        entry.work_dir = path;
        if caller_wd.as_deref() == Some(entry.work_dir.as_path()) {
            return Ok(Some(entry));
        }
        matches.push(entry);
    }

    if let Some(msg) = mismatched {
        return Err(format!("{msg}; switch back or use `--worktree PATH`"));
    }

    if let Some(s) = saved {
        for entry in &matches {
            if entry.work_dir == Path::new(&s.worktree)
                && (s.branch.is_empty() || entry.head.branch.as_deref() == Some(s.branch.as_str()))
            {
                return Ok(Some(entry.clone()));
            }
        }
    }

    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        _ => Err(format!(
            "multiple checkouts for {id}; use `--worktree PATH` or run from the intended checkout"
        )),
    }
}

fn find_worktree_for_branch(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    branch: &str,
) -> Result<Option<(String, PathBuf)>, String> {
    for entry in list_all_checkouts(opened, env)? {
        if entry.invalid_reason.is_some() {
            continue;
        }
        if entry.head.branch.as_deref() == Some(branch) {
            return Ok(Some((entry.name.unwrap_or_default(), entry.work_dir)));
        }
    }
    Ok(None)
}

/// Find an existing checkout (primary or linked worktree) checked out to a task
/// branch for `id` (`refs/heads/task/<id>` or `refs/heads/task/<id>-<suffix>`),
/// if any. Returns `("", path)` for the primary checkout or `(name, path)` for
/// a linked worktree.
pub fn find_task_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    id: &str,
) -> Result<Option<(String, PathBuf)>, String> {
    let (prefix, num_str) = id
        .rsplit_once('-')
        .ok_or_else(|| format!("invalid task id: {id}"))?;
    let number: usize = num_str
        .parse()
        .map_err(|_| format!("invalid task id: {id}"))?;
    let state_dir = repo_state_dir(&opened.common_dir);
    let saved = read_task_session(&state_dir, number)?;
    let cwd = opened
        .work_dir
        .as_deref()
        .unwrap_or(opened.common_dir.as_path());
    Ok(
        find_checkout(opened, cwd, env, prefix, number, None, saved.as_ref())?
            .map(|c| (c.name.unwrap_or_default(), c.work_dir)),
    )
}

/// Ensure the task branch and linked worktree exist, starting from `topic` (or
/// `default_target_branch`) if newly created. Creates a missing custom `Topic:`
/// branch on demand from `default_target_branch` on first launch and starts
/// reruns after merge at the current destination tip (ADR-0009).
pub fn ensure_task_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
    task: &Task,
    custom_worktree: Option<&Path>,
    sig_env: &SignatureEnv,
) -> Result<PathBuf, String> {
    let id = task.id();
    let state_dir = repo_state_dir(&opened.common_dir);
    let saved = read_task_session(&state_dir, task.number)?;
    let cwd = opened
        .work_dir
        .as_deref()
        .unwrap_or(opened.common_dir.as_path());
    if let Some(custom) = custom_worktree {
        if custom.exists() {
            return Ok(custom.to_path_buf());
        }
    } else if let Some(existing) = find_checkout(
        opened,
        cwd,
        env,
        &store.config.prefix,
        task.number,
        None,
        saved.as_ref(),
    )? {
        return Ok(existing.work_dir);
    }

    let default_target = &store.config.default_target_branch;
    let dest_topic = parse_topic(&task.content)?.unwrap_or_else(|| default_target.clone());
    let dest_ref = format!("refs/heads/{dest_topic}");

    let saved_branch = saved
        .as_ref()
        .and_then(|s| (!s.branch.is_empty()).then_some(s.branch.as_str()));
    let retained_list = retained_task_branches(opened, &id)?;
    let fresh = retained_list.is_empty() && saved.is_none();

    let base_id = resolve_or_create_destination(
        opened,
        &state_dir,
        &dest_topic,
        default_target,
        fresh,
        sig_env,
    )?;

    let mut existing_branch = None;
    if let Some(sb) = saved_branch {
        if let Some((ret_branch, ret_id)) = retained_list.iter().find(|(b, _)| b == sb) {
            if !is_ancestor(opened, *ret_id, base_id)? {
                existing_branch = Some(ret_branch.clone());
            }
        }
    } else if retained_list.len() == 1 {
        let (ret_branch, ret_id) = &retained_list[0];
        if !is_ancestor(opened, *ret_id, base_id)? {
            existing_branch = Some(ret_branch.clone());
        }
    } else if retained_list.len() > 1 {
        let mut any_unmerged = false;
        for (_, ret_id) in &retained_list {
            if !is_ancestor(opened, *ret_id, base_id)? {
                any_unmerged = true;
                break;
            }
        }
        if any_unmerged {
            return Err(format!(
                "multiple {id} branches without a checkout; check out the intended branch and pass `--worktree PATH`"
            ));
        }
    }

    if let Some(custom) = custom_worktree {
        let planned_parent = planned_worktree_parent(opened);
        if let Some(parent) = custom.parent() {
            if lexically_clean(parent) == lexically_clean(&planned_parent) {
                ensure_worktree_parent(&planned_parent)?;
            } else {
                fs::create_dir_all(parent).map_err(|e| format!("create worktree parent: {e}"))?;
            }
        }
        let stem = task_worktree_name(&id);
        let branch = match existing_branch {
            Some(b) => b,
            None => {
                let candidate = task_branch_name(&id);
                match reference_exact(opened, &candidate) {
                    Err(_) => {
                        let sigs =
                            resolve_signatures_from_records(&opened.effective_records, sig_env)?;
                        let mut expected = BTreeMap::new();
                        expected.insert(candidate.clone(), None);
                        let tx = RefTransaction::prepare(
                            opened,
                            Some(&candidate),
                            Some(base_id),
                            &expected,
                            Some(sigs.committer),
                            &format!("prepare task worktree {id}"),
                        )
                        .map_err(|e| e.to_string())?;
                        tx.commit().map_err(|e| e.to_string())?;
                        candidate
                    }
                    Ok(existing_ref) => {
                        let checked_out_elsewhere =
                            find_worktree_for_branch(opened, env, &candidate)?.is_some();
                        if !checked_out_elsewhere
                            && existing_ref.id.is_some_and(|old_tip| old_tip == base_id)
                        {
                            candidate
                        } else if !checked_out_elsewhere
                            && existing_ref
                                .id
                                .map(|old_tip| is_ancestor(opened, old_tip, base_id))
                                .transpose()?
                                .unwrap_or(false)
                        {
                            // Rerun-after-merge branch reset (ADR-0009): advance the merged
                            // task branch to the current destination tip.
                            let old_tip = existing_ref.id.unwrap();
                            let sigs = resolve_signatures_from_records(
                                &opened.effective_records,
                                sig_env,
                            )?;
                            let mut expected = BTreeMap::new();
                            expected.insert(candidate.clone(), Some(old_tip));
                            expected.insert(dest_ref.clone(), Some(base_id));
                            let tx = RefTransaction::prepare(
                                opened,
                                Some(&candidate),
                                Some(base_id),
                                &expected,
                                Some(sigs.committer),
                                &format!("reset merged task branch {id}"),
                            )
                            .map_err(|e| e.to_string())?;
                            tx.commit().map_err(|e| e.to_string())?;
                            candidate
                        } else {
                            let fresh_branch = allocate_unique_task_branch(opened, &stem)?;
                            let sigs = resolve_signatures_from_records(
                                &opened.effective_records,
                                sig_env,
                            )?;
                            let mut expected = BTreeMap::new();
                            expected.insert(fresh_branch.clone(), None);
                            let tx = RefTransaction::prepare(
                                opened,
                                Some(&fresh_branch),
                                Some(base_id),
                                &expected,
                                Some(sigs.committer),
                                &format!("prepare task worktree {id}"),
                            )
                            .map_err(|e| e.to_string())?;
                            tx.commit().map_err(|e| e.to_string())?;
                            fresh_branch
                        }
                    }
                }
            }
        };
        let wt_name =
            if fs::symlink_metadata(opened.common_dir.join("worktrees").join(&stem)).is_err() {
                stem
            } else {
                format!("{stem}-{}", random_u32_suffix()?)
            };
        add_attached_worktree(opened, env, &wt_name, custom, &branch)?;
        return Ok(custom.to_path_buf());
    }

    let parent = ensure_worktree_parent(&planned_worktree_parent(opened))?;
    let stem = task_worktree_name(&id);
    let (name, wt_path, branch) =
        reserve_unique_checkout(opened, &parent, &stem, existing_branch.as_deref())?;
    if existing_branch.is_none() {
        let sigs = resolve_signatures_from_records(&opened.effective_records, sig_env)?;
        let mut expected = BTreeMap::new();
        expected.insert(branch.clone(), None);
        let tx = RefTransaction::prepare(
            opened,
            Some(&branch),
            Some(base_id),
            &expected,
            Some(sigs.committer),
            &format!("prepare task worktree {id}"),
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    add_attached_worktree(opened, env, &name, &wt_path, &branch).map_err(|e| {
        format!(
            "worktree setup failed; inspect retained branch {branch} and path {}: {e}",
            wt_path.display()
        )
    })?;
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

fn spawn_hook_streaming(
    cmd_args: &[String],
    workdir: &Path,
    err: &mut dyn Write,
) -> Result<Result<i32, i32>, (Option<i32>, String)> {
    let (mut read_pipe, write_pipe) =
        io::pipe().map_err(|e| (None, format!("create hook pipe: {e}")))?;
    let write_pipe2 = write_pipe
        .try_clone()
        .map_err(|e| (None, format!("clone hook pipe: {e}")))?;

    let mut cmd = Command::new(&cmd_args[0]);
    cmd.args(&cmd_args[1..])
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(write_pipe))
        .stderr(Stdio::from(write_pipe2));

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Err((e.raw_os_error(), e.to_string())),
    };
    drop(cmd);

    let mut buf = [0u8; 4096];
    loop {
        match read_pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let _ = err.write_all(&buf[..n]);
                let _ = err.flush();
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    let status = child
        .wait()
        .map_err(|e| (e.raw_os_error(), e.to_string()))?;
    if let Some(code) = status.code() {
        Ok(Ok(code))
    } else if let Some(sig) = status.signal() {
        Ok(Err(sig))
    } else {
        Ok(Ok(1))
    }
}

/// Run a Git hook if present and executable, following symlinks, falling back
/// to `/bin/sh` on `ENOEXEC`, and streaming hook stdout/stderr directly to
/// `err` (matching Git and Go `internal/cli/hooks.go`).
pub fn run_hook_if_present_streaming(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    hook_name: &str,
    args: &[&str],
    err: &mut dyn Write,
) -> Result<(), String> {
    let Some(hooks_dir) = resolve_hooks_dir(opened, env)? else {
        return Ok(());
    };
    let hook = hooks_dir.join(hook_name);
    let meta = match fs::metadata(&hook) {
        Ok(m) => m,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return Ok(());
        }
        Err(e) => return Err(format!("inspect hook {}: {e}", hook.display())),
    };
    if !meta.file_type().is_file() || (meta.permissions().mode() & 0o111 == 0) {
        return Ok(());
    }
    let mut cmd_args = vec![hook.to_string_lossy().into_owned()];
    cmd_args.extend(args.iter().map(|s| (*s).to_owned()));
    let workdir = opened.work_dir.as_deref().unwrap_or(&opened.common_dir);

    let outcome = match spawn_hook_streaming(&cmd_args, workdir, err) {
        Err((Some(libc::ENOEXEC), _)) => {
            let mut sh_args = Vec::with_capacity(cmd_args.len() + 1);
            sh_args.push("/bin/sh".to_string());
            sh_args.extend(cmd_args);
            cmd_args = sh_args;
            spawn_hook_streaming(&cmd_args, workdir, err)
        }
        other => other,
    };

    match outcome {
        Ok(Ok(0)) => Ok(()),
        Ok(Ok(code)) => Err(format_failure(
            &cmd_args,
            &RunResult {
                code,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: None,
                raw_os_error: None,
            },
        )),
        Ok(Err(sig)) => Err(format_failure(
            &cmd_args,
            &RunResult {
                code: 128 + sig,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(format!("signal: {}", signal_name(sig))),
                raw_os_error: None,
            },
        )),
        Err((raw, msg)) => Err(format_failure(
            &cmd_args,
            &RunResult {
                code: -1,
                stdout: Vec::new(),
                stderr: Vec::new(),
                err: Some(msg),
                raw_os_error: raw,
            },
        )),
    }
}

/// Run a Git hook if present and executable, following symlinks and falling
/// back to `/bin/sh` on `ENOEXEC` (matching Git and Go `internal/cli/hooks.go`).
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
    let meta = match fs::metadata(&hook) {
        Ok(m) => m,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return Ok(());
        }
        Err(e) => return Err(format!("inspect hook {}: {e}", hook.display())),
    };
    if !meta.file_type().is_file() || (meta.permissions().mode() & 0o111 == 0) {
        return Ok(());
    }
    let mut cmd_args = vec![hook.to_string_lossy().into_owned()];
    cmd_args.extend(args.iter().map(|s| (*s).to_owned()));
    let workdir = opened.work_dir.as_deref().unwrap_or(&opened.common_dir);
    let mut res = run_captured(&cmd_args, Some(workdir), None, None, true);
    if res.raw_os_error == Some(libc::ENOEXEC) {
        let mut sh_args = Vec::with_capacity(cmd_args.len() + 1);
        sh_args.push("/bin/sh".to_string());
        sh_args.extend(cmd_args);
        cmd_args = sh_args;
        res = run_captured(&cmd_args, Some(workdir), None, None, true);
    }
    if res.code != 0 || res.err.is_some() {
        return Err(format_failure(&cmd_args, &res));
    }
    Ok(())
}

pub struct EditorDraft {
    pub directory: PathBuf,
    pub path: PathBuf,
    pub label: String,
}

impl EditorDraft {
    pub fn remove(&self) {
        let _ = fs::remove_dir_all(&self.directory);
    }

    pub fn retain_notice(&self, stderr: &mut dyn Write, stderr_is_tty: bool) {
        let raw_path = self.path.display().to_string();
        let display_path = if stderr_is_tty {
            terminal::without_controls(&terminal::plain(&raw_path))
        } else {
            raw_path
        };
        let _ = writeln!(
            stderr,
            "{} was not completed; draft retained at {display_path}",
            self.label
        );
    }
}

pub enum EditorRunError {
    SpawnFailed(String),
    NonZeroExit(String),
    Interrupted(i32),
}

/// Resolve and validate `$VISUAL`, `$EDITOR`, or default `vi` BEFORE printing
/// any stderr prompt or creating draft directories.
pub fn resolve_editor_command() -> Result<Vec<String>, String> {
    for key in ["VISUAL", "EDITOR"] {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                return split_words(&val);
            }
        }
    }
    Ok(vec!["vi".to_string()])
}

/// Create a private `0o700` draft directory under `state_dir` (`task-*` or
/// `edit-*`) and write a `0o600` draft file inside it.
pub fn create_editor_draft(
    state_dir: &Path,
    dir_prefix: &str,
    filename: &str,
    initial: &[u8],
    label: &str,
) -> Result<EditorDraft, String> {
    let state_dir = ensure_state_dir(state_dir)?;
    let dir = create_private_temp_dir(&state_dir, dir_prefix)
        .map_err(|e| format!("create draft tempdir: {e}"))?;
    let draft = dir.join(filename);
    if let Err(e) = write_private_new_file(&draft, initial) {
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("write draft: {e}"));
    }
    Ok(EditorDraft {
        directory: dir,
        path: draft,
        label: label.to_owned(),
    })
}

/// Execute the resolved editor command on `draft_path` with `cwd` as working
/// directory and child stdout redirected to stderr (dup of fd 2).
pub fn run_editor_command(
    command: &[String],
    cwd: &Path,
    draft_path: &Path,
) -> Result<(), EditorRunError> {
    let mut cmd = Vec::with_capacity(command.len() + 1);
    cmd.extend_from_slice(command);
    cmd.push(draft_path.to_string_lossy().into_owned());
    match run_interactive_stdout_to_stderr(&cmd, Some(cwd), &[]) {
        InteractiveOutcome::Exited(0) => Ok(()),
        InteractiveOutcome::Exited(code) => Err(EditorRunError::NonZeroExit(format!(
            "editor failed (exit status {code}); task edit cancelled"
        ))),
        InteractiveOutcome::Signaled(sig) => Err(EditorRunError::NonZeroExit(format!(
            "editor failed (signal: {}); task edit cancelled",
            signal_name(sig)
        ))),
        InteractiveOutcome::Interrupted(sig) => Err(EditorRunError::Interrupted(sig)),
        InteractiveOutcome::SpawnError { message, .. } => Err(EditorRunError::SpawnFailed(
            format!("editor failed ({message}); task edit cancelled"),
        )),
        InteractiveOutcome::WaitError { message } => Err(EditorRunError::NonZeroExit(format!(
            "editor failed ({message}); task edit cancelled"
        ))),
    }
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

const STAGED_ONLY_MASK: u32 =
    STATUS_INDEX_NEW | STATUS_INDEX_MODIFIED | STATUS_INDEX_DELETED | STATUS_INDEX_TYPECHANGE;

fn short_result(s: &str) -> String {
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

fn resolve_destination_tip(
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

fn require_clean_worktree(opened: &OpenedRepository) -> Result<IndexAudit, String> {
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

    let merge_res = (|| -> Result<gix::ObjectId, PublishMergeError> {
        let int_open = open_fail_closed(&int_dir, env, &OpenHooks::default())?;
        if let Err(e) = merge_clean_into_index(&int_open, source_tip) {
            return match e {
                SparseMergeError::Conflict => Err(PublishMergeError::Conflict {
                    where_str: source_where.to_owned(),
                }),
                other => Err(PublishMergeError::Other(other.to_string())),
            };
        }

        // Run `pre-merge-commit` hook before writing `MERGE_MSG`.
        run_hook_if_present_streaming(&int_open, env, "pre-merge-commit", &[], err)?;

        // Write `MERGE_MSG` with `Merge <ID>: <title>\n` (Go `internal/cli/merge.go:353`).
        let msg_path = int_open.git_dir.join("MERGE_MSG");
        let initial_msg = format!("Merge {task_id}: {task_title}\n");
        atomic_write(&msg_path, initial_msg.as_bytes())?;
        let msg_path_str = msg_path.to_string_lossy().into_owned();

        // Run `prepare-commit-msg <MERGE_MSG> merge` and `commit-msg <MERGE_MSG>`.
        run_hook_if_present_streaming(
            &int_open,
            env,
            "prepare-commit-msg",
            &[&msg_path_str, "merge"],
            err,
        )?;
        run_hook_if_present_streaming(&int_open, env, "commit-msg", &[&msg_path_str], err)?;

        // Re-read `MERGE_MSG` fail-closed (regular file, no symlinks/FIFOs) and
        // re-read the on-disk index tree in case hooks edited either.
        let (msg_bytes, _) = read_bounded_regular_file(&msg_path, true, 16 << 20)
            .map_err(|e| PublishMergeError::Other(format!("read MERGE_MSG: {e}")))?;
        let msg = String::from_utf8(msg_bytes)
            .map_err(|_| PublishMergeError::Other("MERGE_MSG must be valid UTF-8".to_string()))?;
        let tree_id = write_index_tree(&int_open)?;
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
        Ok(commit_id)
    })();

    // Clean up temporary integration worktree.
    let _ = fs::remove_dir_all(&int_parent);
    let _ = fs::remove_dir_all(opened.common_dir.join("worktrees").join(&int_name));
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
        verify_merge_signature(&sig_policy, &payload_bytes, &sig_bytes, crypto_dir, None).map_err(
            |e| PublishMergeError::Other(format!("verify incoming commit signature: {e}")),
        )?;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowError {
    Message(String),
    Exit {
        code: i32,
        message: String,
    },
    Interrupted(i32),
    /// Error has already been presented directly to stderr or a background log
    /// file and should exit with `code` without a duplicate `tasks: ...` diagnostic.
    Reported(i32),
}

impl WorkflowError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Message(_) => 1,
            Self::Exit { code, .. } | Self::Reported(code) => {
                if *code != 0 {
                    *code
                } else {
                    1
                }
            }
            Self::Interrupted(sig) => 128 + sig,
        }
    }
}

impl From<String> for WorkflowError {
    fn from(msg: String) -> Self {
        Self::Message(msg)
    }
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
fn merge_task_locked(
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

            if !claim.worktree.is_empty() {
                claim.reason = short_result(&reason_text);
                let _ = write_task_session(&state_dir, number, &claim);
            }
            let _ = store.commit_status_for_topic(number, "blocked", None, Some(&topic), sig_env);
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedLaunch {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub task_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub topic: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub checkout: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub log: String,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub pid: u32,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedReady {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<DetachedLaunch>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub exit_code: i32,
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

pub struct DetachedReadyReporter {
    file: Option<fs::File>,
    sent: bool,
    pub log_path: String,
}

impl DetachedReadyReporter {
    /// Construct a readiness reporter from an already-owned file or descriptor.
    pub fn from_file(file: impl Into<fs::File>, log_path: String) -> Self {
        Self {
            file: Some(file.into()),
            sent: false,
            log_path,
        }
    }

    /// Validate an inherited readiness pipe file descriptor (`fd >= 3`), mark
    /// it `FD_CLOEXEC` so child processes never inherit it, verify it via
    /// `fstat`, and take exclusive ownership of it in a reporter (matching Go
    /// `runDetachedCommand`).
    ///
    /// # Safety
    ///
    /// If `fd >= 3` refers to an open file descriptor in this process, the
    /// caller must guarantee exclusive ownership of `fd` (for example, a
    /// descriptor inherited across `exec` specifically for this worker) and
    /// that no other `OwnedFd`, `File`, or handle in the process owns, borrows,
    /// or will independently close `fd`. Passing a `< 3` or closed descriptor
    /// fails closed with `Err` without adopting it; passing an open descriptor
    /// owned elsewhere violates I/O safety (double-close or closing an
    /// unrelated descriptor).
    pub unsafe fn from_raw_fd_validated(fd: i32) -> Result<Self, String> {
        if fd < 3 {
            return Err(format!("invalid --ready-fd value: {fd}"));
        }
        // SAFETY: `fd >= 3`, and `F_GETFD`/`F_SETFD` take no pointer
        // arguments. If `fd` is not open, `F_GETFD` fails closed (`EBADF`); if
        // open, the caller guarantees exclusive ownership under `# Safety`.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags < 0 {
                return Err(format!(
                    "invalid readiness descriptor: {}",
                    io::Error::last_os_error()
                ));
            }
            if libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
                return Err(format!(
                    "invalid readiness descriptor: {}",
                    io::Error::last_os_error()
                ));
            }
        }
        // SAFETY: `fcntl(F_GETFD)` confirmed `fd >= 3` is an open descriptor,
        // and the caller guarantees exclusive ownership under `# Safety`,
        // transferring sole ownership to `file`.
        let file = unsafe { fs::File::from_raw_fd(fd) };
        if let Err(e) = file.metadata() {
            return Err(format!("invalid readiness descriptor: {e}"));
        }
        Ok(Self::from_file(file, String::new()))
    }

    pub fn is_sent(&self) -> bool {
        self.sent
    }

    pub fn report_success(&mut self, info: DetachedLaunch) -> Result<(), String> {
        if self.sent {
            return Ok(());
        }
        self.sent = true;
        if let Some(mut f) = self.file.take() {
            let msg = DetachedReady {
                ok: true,
                launch: Some(info),
                error: String::new(),
                exit_code: 0,
            };
            let mut line = serde_json::to_string(&msg).map_err(|e| e.to_string())?;
            line.push('\n');
            f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
            let _ = f.flush();
        }
        Ok(())
    }

    pub fn report_error(&mut self, code: i32, error: &str) {
        if self.sent {
            return;
        }
        self.sent = true;
        if let Some(mut f) = self.file.take() {
            let msg = DetachedReady {
                ok: false,
                launch: None,
                error: error.to_owned(),
                exit_code: if code != 0 { code } else { 1 },
            };
            if let Ok(mut line) = serde_json::to_string(&msg) {
                line.push('\n');
                let _ = f.write_all(line.as_bytes());
                let _ = f.flush();
            }
        }
    }
}

pub struct DetachedRuntime {
    pub ready: DetachedReadyReporter,
    pub log_file: Option<fs::File>,
    pub log_path: PathBuf,
    pub redirect_fd2: bool,
}

impl DetachedRuntime {
    pub fn switch_log(&mut self, path: &Path) -> Result<(), String> {
        let file = open_regular_truncate(path, 0o600)
            .map_err(|e| format!("open run log {}: {e}", path.display()))?;
        if self.redirect_fd2 {
            // SAFETY: `file` is a live owned log descriptor and `STDERR_FILENO`
            // is the standard error descriptor slot; `dup2` takes no pointers
            // and leaves `file` valid and owned by `self`.
            let rc = unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) };
            if rc < 0 {
                return Err(format!(
                    "redirect stderr to {}: {}",
                    path.display(),
                    io::Error::last_os_error()
                ));
            }
        }
        self.log_path = path.to_path_buf();
        self.ready.log_path = path.display().to_string();
        self.log_file = Some(file);
        Ok(())
    }
}

pub fn print_detached_launch(out: &mut dyn Write, p: Presentation, info: &DetachedLaunch) {
    let _ = writeln!(
        out,
        "{}\nTopic: {}\nCheckout: {}\nSession: {}\nLog: {}\nPID: {}",
        p.task(&info.task_id, &info.title, ": "),
        p.inline(&info.topic),
        p.inline(&info.checkout),
        p.inline(&info.session),
        p.inline(&info.log),
        info.pid,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn run_detached_command(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &mut TaskStore<'_>,
    user_cfg: &UserConfig,
    reporter: DetachedReadyReporter,
    numbers: &[usize],
    model: Option<&str>,
    prompt: Option<&str>,
    custom_worktree: Option<&Path>,
    no_merge: bool,
    sig_env: &SignatureEnv,
) -> Result<(), WorkflowError> {
    let mut detached = DetachedRuntime {
        ready: reporter,
        log_file: None,
        log_path: PathBuf::new(),
        redirect_fd2: true,
    };
    let state_dir = repo_state_dir(&opened.common_dir);
    if let Err(e) = ensure_state_dir(&state_dir) {
        detached.ready.report_error(1, &e);
        return Err(WorkflowError::Reported(1));
    }

    for &n in numbers {
        let mut sink_out = io::sink();
        let mut sink_err = io::sink();
        let res = launch_pi_with_detached(
            opened,
            env,
            store,
            user_cfg,
            n,
            false,
            model,
            prompt,
            custom_worktree,
            no_merge,
            sig_env,
            &mut sink_out,
            &mut sink_err,
            Presentation::default(),
            Presentation::default(),
            None,
            Some(&mut detached),
        );
        if let Err(e) = res {
            let code = e.exit_code();
            return match e {
                WorkflowError::Interrupted(sig) => {
                    if !detached.ready.is_sent() {
                        detached.ready.report_error(
                            128 + sig,
                            &format!("Pi interrupted: {}", signal_name(sig)),
                        );
                    }
                    Err(WorkflowError::Interrupted(sig))
                }
                WorkflowError::Reported(c) => {
                    if !detached.ready.is_sent() {
                        detached.ready.report_error(c, "background run failed");
                    }
                    Err(WorkflowError::Reported(c))
                }
                WorkflowError::Message(m) | WorkflowError::Exit { message: m, .. } => {
                    if !detached.ready.is_sent() {
                        detached.ready.report_error(code, &m);
                        Err(WorkflowError::Reported(code))
                    } else if let Some(ref mut log_file) = detached.log_file {
                        let _ = writeln!(log_file, "tasks: {m}");
                        let _ = log_file.flush();
                        Err(WorkflowError::Reported(code))
                    } else {
                        Err(WorkflowError::Exit { code, message: m })
                    }
                }
            };
        }
    }
    Ok(())
}

const STARTUP_CANCEL_GRACE: Duration = Duration::from_secs(2);

enum DetachedStartError {
    Interrupted(i32),
    Failed { code: i32, message: String },
}

fn wait_child_exit_code(child: &mut Child) -> (i32, Option<String>) {
    match child.wait() {
        Ok(st) if st.success() => (0, None),
        Ok(st) => {
            if let Some(sig) = st.signal() {
                (128 + sig, Some(format!("signal: {}", signal_name(sig))))
            } else {
                let code = st.code().unwrap_or(1);
                (
                    if code != 0 { code } else { 1 },
                    Some(format!("exit status {code}")),
                )
            }
        }
        Err(e) => (1, Some(e.to_string())),
    }
}

fn terminate_startup_child(child: &mut Child) {
    let pgid = -(child.id() as libc::pid_t);
    // SAFETY: `child` was spawned with `setsid()` (`pgid == child.id()`) and
    // has not yet been reaped, so its PID/PGID cannot have been reused.
    unsafe {
        libc::kill(pgid, libc::SIGTERM);
    }
    let deadline = Instant::now() + STARTUP_CANCEL_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    // SAFETY: `try_wait()` only returned `Ok(None)` above, so `child` is still
    // unreaped and its PID/PGID cannot have been reused before `child.wait()`.
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
    }
    let _ = child.wait();
}

#[allow(clippy::too_many_arguments)]
fn start_detached_worker(
    cwd: &Path,
    env: &DiscoveryEnv,
    sig_env: &SignatureEnv,
    numbers: &[usize],
    model: Option<&str>,
    prompt: Option<&str>,
    worktree: Option<&Path>,
    no_merge: bool,
    detach: bool,
    signals: Option<&WatchSignalGuard>,
) -> Result<(DetachedLaunch, Option<Child>), DetachedStartError> {
    if let Some(sig) = signals.and_then(WatchSignalGuard::pending_stop_signal) {
        return Err(DetachedStartError::Interrupted(sig));
    }
    let exe = std::env::current_exe().map_err(|e| DetachedStartError::Failed {
        code: 1,
        message: format!("locate tasks executable: {e}"),
    })?;
    let (mut read_pipe, write_pipe) = io::pipe().map_err(|e| DetachedStartError::Failed {
        code: 1,
        message: format!("create detached readiness pipe: {e}"),
    })?;
    let write_raw = write_pipe.as_raw_fd();

    let mut cmd = std::process::Command::new(exe);
    cmd.current_dir(cwd);
    cmd.arg(crate::cli::args::DETACHED_COMMAND_NAME);
    cmd.arg(format!("--ready-fd={write_raw}"));
    if no_merge {
        cmd.arg("--no-merge");
    }
    if let Some(m) = model {
        cmd.arg(format!("--model={m}"));
    }
    if let Some(p) = prompt {
        cmd.arg(format!("--prompt={p}"));
    }
    if let Some(wt) = worktree {
        let abs = if wt.is_absolute() {
            wt.to_path_buf()
        } else {
            cwd.join(wt)
        };
        let mut arg = OsString::from("--worktree=");
        arg.push(abs.as_os_str());
        cmd.arg(arg);
    }
    for n in numbers {
        cmd.arg(n.to_string());
    }
    apply_worker_env(&mut cmd, env, sig_env);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());

    // SAFETY: Runs in the forked child before `execve` and only invokes
    // async-signal-safe libc calls (`setsid`, `fcntl`, `sigemptyset`,
    // `sigaddset`, `sigaction`, `sigprocmask`). `write_raw` is the live write
    // end of `write_pipe` (kept open in the parent until after `spawn()`), and
    // `sa`/`set` are stack C POD structs where zeroing before `sigemptyset` is
    // valid.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            let flags = libc::fcntl(write_raw, libc::F_GETFD);
            if flags == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(write_raw, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGPIPE, &sa, std::ptr::null_mut());
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|e| DetachedStartError::Failed {
        code: 1,
        message: format!("spawn background task runner: {e}"),
    })?;
    // Close parent's write end so EOF is observed if the child exits early.
    drop(write_pipe);

    const MAX_READY_BYTES: usize = 64 * 1024;
    let mut data = Vec::new();
    if let Some(guard) = signals {
        let read_raw = read_pipe.as_raw_fd();
        let sig_r = guard.stop_read_fd();
        // SAFETY: `read_raw` belongs to the live owned `read_pipe` and
        // `F_GETFL`/`F_SETFL` take no pointer arguments.
        unsafe {
            let flags = libc::fcntl(read_raw, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(read_raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
        let mut buf = [0u8; 4096];
        loop {
            if let Some(sig) = guard.pending_stop_signal() {
                drop(read_pipe);
                terminate_startup_child(&mut child);
                return Err(DetachedStartError::Interrupted(sig));
            }
            let mut pfds = [
                libc::pollfd {
                    fd: read_raw,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: sig_r,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: `pfds` is a valid 2-element `libc::pollfd` array
            // matching `nfds = 2`; `read_raw` is owned by `read_pipe` and
            // `sig_r` is a process-lifetime self-pipe descriptor.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
            if rc < 0 {
                if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                let (code, _) = wait_child_exit_code(&mut child);
                return Err(DetachedStartError::Failed {
                    code: if code != 0 { code } else { 1 },
                    message: format!(
                        "read background worker readiness: {}",
                        io::Error::last_os_error()
                    ),
                });
            }
            if let Some(sig) = guard.pending_stop_signal() {
                drop(read_pipe);
                terminate_startup_child(&mut child);
                return Err(DetachedStartError::Interrupted(sig));
            }
            if pfds[1].revents != 0 {
                if let Some(sig) = guard.drain_stale_stop_wake() {
                    drop(read_pipe);
                    terminate_startup_child(&mut child);
                    return Err(DetachedStartError::Interrupted(sig));
                }
            }
            if pfds[0].revents != 0 {
                match read_pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if data.len() + n > MAX_READY_BYTES {
                            drop(read_pipe);
                            terminate_startup_child(&mut child);
                            return Err(DetachedStartError::Failed {
                                code: 1,
                                message: "background worker readiness message too large"
                                    .to_string(),
                            });
                        }
                        data.extend_from_slice(&buf[..n]);
                        if data.contains(&b'\n') {
                            break;
                        }
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::Interrupted
                            || e.kind() == io::ErrorKind::WouldBlock =>
                    {
                        continue;
                    }
                    Err(e) => {
                        let (code, _) = wait_child_exit_code(&mut child);
                        return Err(DetachedStartError::Failed {
                            code: if code != 0 { code } else { 1 },
                            message: format!("read background worker readiness: {e}"),
                        });
                    }
                }
            }
        }
        drop(read_pipe);
    } else {
        let mut buf = [0u8; 4096];
        loop {
            match read_pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if data.len() + n > MAX_READY_BYTES {
                        let _ = child.wait();
                        return Err(DetachedStartError::Failed {
                            code: 1,
                            message: "background worker readiness message too large".to_string(),
                        });
                    }
                    data.extend_from_slice(&buf[..n]);
                    if data.contains(&b'\n') {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let (code, _) = wait_child_exit_code(&mut child);
                    return Err(DetachedStartError::Failed {
                        code: if code != 0 { code } else { 1 },
                        message: format!("read background worker readiness: {e}"),
                    });
                }
            }
        }
        drop(read_pipe);
    }

    let line = String::from_utf8_lossy(&data);
    let trimmed = line.trim();
    if !trimmed.is_empty() {
        if let Ok(ready) = serde_json::from_str::<DetachedReady>(trimmed) {
            if ready.ok {
                let launch = ready.launch.ok_or_else(|| {
                    let _ = child.wait();
                    DetachedStartError::Failed {
                        code: 1,
                        message: "background worker reported readiness without launch details"
                            .to_string(),
                    }
                })?;
                if detach {
                    return Ok((launch, None));
                }
                return Ok((launch, Some(child)));
            }
            let _ = child.wait();
            let msg = if ready.error.is_empty() {
                "background worker failed to start".to_string()
            } else {
                ready.error
            };
            let code = if ready.exit_code != 0 {
                ready.exit_code
            } else {
                1
            };
            return Err(DetachedStartError::Failed { code, message: msg });
        }
    }

    let (code, wait_desc) = wait_child_exit_code(&mut child);
    let exit_code = if code != 0 { code } else { 1 };
    let message = match wait_desc {
        Some(desc) => format!("background worker exited before ready: {desc}"),
        None => "background worker exited before ready".to_string(),
    };
    Err(DetachedStartError::Failed {
        code: exit_code,
        message,
    })
}

/// Spawn detached background worker(s) running `tasks __run-detached` with a
/// readiness pipe, printing Go's 6-line launch block(s) once ready.
#[allow(clippy::too_many_arguments)]
pub fn launch_detached_background(
    cwd: &Path,
    env: &DiscoveryEnv,
    opened: &OpenedRepository,
    store: &TaskStore<'_>,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    model: Option<&str>,
    prompt: Option<&str>,
    worktree: Option<&Path>,
    no_merge: bool,
    parallel: bool,
    out: &mut dyn Write,
    out_pres: Presentation,
) -> Result<(), WorkflowError> {
    if parallel && numbers.len() > 1 {
        let _ = prevalidate_parallel_launch(cwd, opened, env, store, numbers, sig_env, true)
            .map_err(WorkflowError::Message)?;
        let mut results: Vec<Result<DetachedLaunch, DetachedStartError>> =
            Vec::with_capacity(numbers.len());
        std::thread::scope(|scope| {
            let handles: Vec<_> = numbers
                .iter()
                .map(|&n| {
                    scope.spawn(move || {
                        start_detached_worker(
                            cwd,
                            env,
                            sig_env,
                            &[n],
                            model,
                            prompt,
                            None,
                            no_merge,
                            true,
                            None,
                        )
                        .map(|(launch, _)| launch)
                    })
                })
                .collect();
            for h in handles {
                results.push(h.join().unwrap_or_else(|_| {
                    Err(DetachedStartError::Failed {
                        code: 1,
                        message: "background worker thread panicked".to_string(),
                    })
                }));
            }
        });
        let mut printed = 0usize;
        let mut errs = Vec::new();
        let mut first_code: Option<i32> = None;
        for (i, res) in results.into_iter().enumerate() {
            match res {
                Ok(info) => {
                    if printed > 0 {
                        let _ = writeln!(out);
                    }
                    print_detached_launch(out, out_pres, &info);
                    printed += 1;
                }
                Err(DetachedStartError::Failed { code, message }) => {
                    if first_code.is_none() && code != 0 {
                        first_code = Some(code);
                    }
                    let id = format_id(&store.config.prefix, numbers[i]);
                    errs.push(prefix_task_error(&id, &message));
                }
                Err(DetachedStartError::Interrupted(sig)) => {
                    return Err(WorkflowError::Interrupted(sig));
                }
            }
        }
        if !errs.is_empty() {
            return Err(WorkflowError::Exit {
                code: first_code.unwrap_or(1),
                message: errs.join("\n"),
            });
        }
        return Ok(());
    }

    let (info, _) = start_detached_worker(
        cwd, env, sig_env, numbers, model, prompt, worktree, no_merge, true, None,
    )
    .map_err(|e| match e {
        DetachedStartError::Interrupted(sig) => WorkflowError::Interrupted(sig),
        DetachedStartError::Failed { code, message } => WorkflowError::Exit { code, message },
    })?;
    print_detached_launch(out, out_pres, &info);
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
        cmd.arg(format!("--model={m}"));
    }
    if let Some(p) = prompt {
        cmd.arg(format!("--prompt={p}"));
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
    // SAFETY: Runs in the forked child before `execve` and only calls
    // `setsid()`, which is async-signal-safe and detaches the worker into its
    // own session and process group.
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

pub const PARALLEL_TERMINATE_GRACE: Duration = Duration::from_secs(5);

pub fn run_log_path(state_dir: &Path, number: usize) -> PathBuf {
    state_dir.join(format!("run-{number}.log"))
}

pub fn find_executable_in_path(
    name: &str,
    path_env: Option<&OsStr>,
    _cwd: &Path,
) -> Option<PathBuf> {
    let path_env = path_env?;
    for dir in std::env::split_paths(path_env) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(name);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return Some(candidate);
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParallelError {
    Interrupted(i32),
    Exit { code: i32, message: String },
}

pub type ParallelWorkerCmdBuilder<'a> = &'a dyn Fn(usize, &Path) -> Result<Command, String>;

/// Configuration for `launch_parallel_runs`.
pub struct ParallelRunOptions<'a> {
    pub model: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub no_merge: bool,
    /// Interactive terminal watch view enabled (stdin & stdout are TTY and TERM != "dumb").
    pub interactive_watch: bool,
    /// Output presentation (based on stdout TTY / NO_COLOR / TERM / columns).
    pub presentation: Presentation,
    /// Grace period after forwarding SIGINT/SIGTERM to worker process groups before SIGKILL.
    pub terminate_grace: Duration,
    /// Install process-wide SIGINT/SIGTERM/SIGWINCH handlers (true in production CLI).
    pub install_signals: bool,
    /// Optional override building each worker's `Command` (before stdio redirection to
    /// `run-<N>.log` and `setsid()`). When `None`, spawns `<current_exe> run <N> ...`.
    pub build_worker_cmd: Option<ParallelWorkerCmdBuilder<'a>>,
    /// Check that `pi` is present on `PATH` before spawning workers.
    pub check_pi_on_path: bool,
}

impl Default for ParallelRunOptions<'_> {
    fn default() -> Self {
        Self {
            model: None,
            prompt: None,
            no_merge: false,
            interactive_watch: false,
            presentation: Presentation::default(),
            terminate_grace: PARALLEL_TERMINATE_GRACE,
            install_signals: true,
            build_worker_cmd: None,
            check_pi_on_path: true,
        }
    }
}

struct WorkerState {
    /// Set under `state` after `waitid(P_PID, pid, ..., WEXITED | WNOWAIT)`
    /// returns and strictly before `child.wait()` reaps `pid`. Once `true`,
    /// `terminate` must never signal `-pgid`.
    exited: bool,
    /// Set under `state` once `child.wait()` has reaped `pid` and populated
    /// `exit_result`.
    reaped: bool,
    exit_result: Option<Result<(), (i32, String)>>,
}

struct ManagedWorker {
    pid: u32,
    log_path: PathBuf,
    state: Mutex<WorkerState>,
    cvar: Condvar,
}

impl ManagedWorker {
    fn new(pid: u32, log_path: PathBuf) -> Self {
        Self {
            pid,
            log_path,
            state: Mutex::new(WorkerState {
                exited: false,
                reaped: false,
                exit_result: None,
            }),
            cvar: Condvar::new(),
        }
    }

    fn terminate(&self, sig: i32, grace: Duration) {
        let forward_sig = if sig == libc::SIGINT || sig == libc::SIGTERM {
            sig
        } else {
            libc::SIGTERM
        };
        let pid = self.pid as libc::pid_t;
        let mut guard = self.state.lock().unwrap();
        if !guard.exited && pid > 1 {
            let pgid = -pid;
            // SAFETY: `setsid()` placed the worker in its own process group
            // `pgid == pid`. `guard.exited` is `false` while holding
            // `self.state`, and `spawn_worker_monitor` sets `guard.exited = true`
            // under `self.state` strictly before calling `child.wait()`, so `pid`
            // has not been reaped and cannot have been reused.
            unsafe {
                libc::kill(pgid, forward_sig);
            }
            let deadline = Instant::now() + grace;
            while !guard.exited {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (g, _) = self.cvar.wait_timeout(guard, deadline - now).unwrap();
                guard = g;
            }
            if !guard.exited {
                // SAFETY: `guard.exited` is still `false` under `self.state`,
                // so `child.wait()` has not started and `pid` cannot have been
                // reaped or reused; escalate to SIGKILL on the worker process
                // group.
                unsafe {
                    libc::kill(pgid, libc::SIGKILL);
                }
            }
        }
        while !guard.reaped {
            guard = self.cvar.wait(guard).unwrap();
        }
    }

    fn take_result(&self) -> Result<(), (i32, String)> {
        let guard = self.state.lock().unwrap();
        guard
            .exit_result
            .clone()
            .unwrap_or_else(|| Err((1, "worker did not report exit status".to_string())))
    }
}

fn terminate_all_workers(workers: &[Arc<ManagedWorker>], sig: i32, grace: Duration) {
    std::thread::scope(|s| {
        for worker in workers {
            s.spawn(move || {
                worker.terminate(sig, grace);
            });
        }
    });
}

fn spawn_worker_monitor(
    mut child: Child,
    worker: Arc<ManagedWorker>,
    remaining: Option<Arc<AtomicUsize>>,
    done_writer: Option<Arc<Mutex<Option<io::PipeWriter>>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let pid = child.id() as libc::pid_t;
        // Wait for the worker to exit WITHOUT reaping it (`WNOWAIT`) so its
        // PID cannot be recycled while `ManagedWorker::terminate` may still
        // signal `-pgid`.
        wait_child_nowait(pid);
        {
            let mut guard = worker.state.lock().unwrap();
            guard.exited = true;
            worker.cvar.notify_all();
        }
        let res = match child.wait() {
            Ok(st) if st.success() => Ok(()),
            Ok(st) => {
                let (code, msg) = if let Some(sig) = st.signal() {
                    (128 + sig, format!("terminated by signal {sig}"))
                } else {
                    let c = st.code().unwrap_or(1);
                    (c, format!("exit status {c}"))
                };
                Err((code, msg))
            }
            Err(e) => Err((1, format!("wait failed: {e}"))),
        };
        {
            let mut guard = worker.state.lock().unwrap();
            guard.exit_result = Some(res);
            guard.reaped = true;
            worker.cvar.notify_all();
        }
        if let Some(rem) = remaining {
            if rem.fetch_sub(1, Ordering::AcqRel) == 1 {
                if let Some(writer) = done_writer {
                    let _ = writer.lock().unwrap().take();
                }
            }
        }
    })
}

fn poll_done_fd(done_fd: i32, dur: Option<Duration>) -> WatchWaitEvent {
    let deadline = dur.map(|d| Instant::now() + d);
    loop {
        let timeout_ms = match deadline {
            Some(dl) => {
                let remaining = dl.saturating_duration_since(Instant::now());
                remaining.as_millis().min(i32::MAX as u128) as libc::c_int
            }
            None => -1,
        };
        let mut pfd = libc::pollfd {
            fd: done_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `&mut pfd` points to a single initialized `libc::pollfd`
        // matching `nfds = 1`, and `done_fd` stays open across the wait.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 && pfd.revents != 0 {
            return WatchWaitEvent::Done;
        }
        if rc == 0 || deadline.is_some_and(|dl| Instant::now() >= dl) {
            return WatchWaitEvent::Timeout;
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return WatchWaitEvent::Timeout;
        }
    }
}

fn apply_worker_env(cmd: &mut Command, env: &DiscoveryEnv, sig_env: &SignatureEnv) {
    if let Some(ref home) = env.home {
        cmd.env("HOME", home);
    }
    if let Some(ref xdg) = env.xdg_config_home {
        cmd.env("XDG_CONFIG_HOME", xdg);
    }
    if env.git_config_nosystem {
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    }
    if let Some(ref global) = env.git_config_global {
        cmd.env("GIT_CONFIG_GLOBAL", global);
    }
    if let Some(ref system) = env.git_config_system {
        cmd.env("GIT_CONFIG_SYSTEM", system);
    }
    if let Some(ref v) = sig_env.author_name {
        cmd.env("GIT_AUTHOR_NAME", v);
    }
    if let Some(ref v) = sig_env.author_email {
        cmd.env("GIT_AUTHOR_EMAIL", v);
    }
    if let Some(ref v) = sig_env.author_date {
        cmd.env("GIT_AUTHOR_DATE", v);
    }
    if let Some(ref v) = sig_env.committer_name {
        cmd.env("GIT_COMMITTER_NAME", v);
    }
    if let Some(ref v) = sig_env.committer_email {
        cmd.env("GIT_COMMITTER_EMAIL", v);
    }
    if let Some(ref v) = sig_env.committer_date {
        cmd.env("GIT_COMMITTER_DATE", v);
    }
}

fn prefix_task_error(id: &str, msg: &str) -> String {
    if msg.starts_with(id) {
        msg.to_owned()
    } else {
        format!("{id}: {msg}")
    }
}

#[derive(Debug, Default)]
struct FinalParallelTask {
    title: String,
    status: String,
    reason: String,
}

fn inspect_final_parallel_tasks(
    cwd: &Path,
    env: &DiscoveryEnv,
    state_dir: &Path,
    numbers: &[usize],
) -> HashMap<usize, FinalParallelTask> {
    let mut results: HashMap<usize, FinalParallelTask> = HashMap::with_capacity(numbers.len());
    if let Ok(opened) = open_fail_closed(cwd, env, &OpenHooks::default()) {
        if let Ok(store) = TaskStore::open(&opened, env) {
            for &n in numbers {
                if let Ok(task) = store.read(n) {
                    results.insert(
                        n,
                        FinalParallelTask {
                            title: task.title,
                            status: task.status,
                            reason: String::new(),
                        },
                    );
                }
            }
        }
    }
    for &n in numbers {
        if let Ok(Some(record)) = read_task_session(state_dir, n) {
            if !record.reason.is_empty() {
                results.entry(n).or_default().reason = record.reason;
            }
        }
    }
    results
}

fn prevalidate_parallel_launch(
    cwd: &Path,
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    check_pi_on_path: bool,
) -> Result<(String, PathBuf, HashMap<usize, String>), String> {
    let _ = branch_signatures(opened, env, STORE_BRANCH, sig_env)?;
    let default_target = &store.config.default_target_branch;
    let mut titles = HashMap::with_capacity(numbers.len());
    for &n in numbers {
        let task = store.read_working(n)?;
        let _ = resolve_task_destination(&task, default_target)?;
        titles.insert(n, task.title);
    }
    if check_pi_on_path
        && find_executable_in_path("pi", std::env::var_os("PATH").as_deref(), cwd).is_none()
    {
        return Err("pi executable not found on PATH".to_string());
    }
    let state_dir = repo_state_dir(&opened.common_dir);
    ensure_state_dir(&state_dir)?;
    Ok((store.config.prefix.clone(), state_dir, titles))
}

/// Run multiple task numbers concurrently in isolated worker processes with
/// stdout/stderr redirected to per-task `run-<N>.log` files under
/// `<common_dir>/tasks/`, matching Go `main:internal/cli/parallel.go`.
///
/// Waits directly on `child.wait()` (never blocking on pipe EOF if a detached
/// grandchild inherits stdout/stderr), presents a scoped live watch view on an
/// interactive terminal, forwards `SIGINT`/`SIGTERM` to worker process groups
/// with a grace period before `SIGKILL`, and prints a concise per-task summary.
#[allow(clippy::too_many_arguments)]
pub fn launch_parallel_runs(
    cwd: &Path,
    env: &DiscoveryEnv,
    opened: &OpenedRepository,
    store: &TaskStore<'_>,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    opts: ParallelRunOptions<'_>,
    out: &mut dyn Write,
    status_sink: Option<(&mut ProgramStatus, &mut dyn Write)>,
) -> Result<(), ParallelError> {
    let status_writer = match status_sink {
        Some((ps, sink)) => StatusWriter::Separate(ps, sink),
        None => StatusWriter::None,
    };
    launch_parallel_runs_inner(
        cwd,
        env,
        opened,
        store,
        numbers,
        sig_env,
        opts,
        out,
        status_writer,
    )
}

/// Variant of `launch_parallel_runs` that emits OSC 7501 status updates
/// directly to `out` (`ctx.stdout`), matching Go `internal/cli/parallel.go`.
#[allow(clippy::too_many_arguments)]
pub fn launch_parallel_runs_with_stdout_status(
    cwd: &Path,
    env: &DiscoveryEnv,
    opened: &OpenedRepository,
    store: &TaskStore<'_>,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    opts: ParallelRunOptions<'_>,
    out: &mut dyn Write,
    prog_status: Option<&mut ProgramStatus>,
) -> Result<(), ParallelError> {
    let status_writer = match prog_status {
        Some(ps) => StatusWriter::SameAsOut(ps),
        None => StatusWriter::None,
    };
    launch_parallel_runs_inner(
        cwd,
        env,
        opened,
        store,
        numbers,
        sig_env,
        opts,
        out,
        status_writer,
    )
}

#[allow(clippy::too_many_arguments)]
fn launch_parallel_runs_inner(
    cwd: &Path,
    env: &DiscoveryEnv,
    opened: &OpenedRepository,
    store: &TaskStore<'_>,
    numbers: &[usize],
    sig_env: &SignatureEnv,
    opts: ParallelRunOptions<'_>,
    out: &mut dyn Write,
    mut status_writer: StatusWriter<'_>,
) -> Result<(), ParallelError> {
    let (prefix, state_dir, titles) = prevalidate_parallel_launch(
        cwd,
        opened,
        env,
        store,
        numbers,
        sig_env,
        opts.check_pi_on_path,
    )
    .map_err(|message| ParallelError::Exit { code: 1, message })?;

    let signals = if opts.install_signals {
        Some(
            WatchSignalGuard::install()
                .map_err(|message| ParallelError::Exit { code: 1, message })?,
        )
    } else {
        None
    };

    status_writer.working(out);

    enum SpawnOutcome {
        Started(Child, PathBuf, Option<String>),
        Failed(i32, String),
        Interrupted(i32),
    }

    let mut spawn_outcomes: Vec<SpawnOutcome> = Vec::with_capacity(numbers.len());
    let mut interrupted_sig: Option<i32> = None;

    if let Some(builder) = opts.build_worker_cmd {
        for &n in numbers {
            if let Some(sig) = signals
                .as_ref()
                .and_then(WatchSignalGuard::pending_stop_signal)
            {
                interrupted_sig = Some(sig);
                break;
            }
            let log_path = run_log_path(&state_dir, n);
            let outcome = (|| -> Result<(Child, PathBuf), String> {
                let log_out = open_regular_truncate(&log_path, 0o600)
                    .map_err(|e| format!("open run log {}: {e}", log_path.display()))?;
                let log_err = log_out
                    .try_clone()
                    .map_err(|e| format!("clone run log {}: {e}", log_path.display()))?;
                let mut cmd = builder(n, &log_path)?;
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::from(log_out))
                    .stderr(Stdio::from(log_err));
                // SAFETY: `setsid()` is async-signal-safe and places each worker in
                // its own session & process group (`pgid == child.id()`).
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
                let child = cmd
                    .spawn()
                    .map_err(|e| format!("spawn parallel worker for task {n}: {e}"))?;
                Ok((child, log_path))
            })();
            match outcome {
                Ok((child, lp)) => spawn_outcomes.push(SpawnOutcome::Started(child, lp, None)),
                Err(e) => spawn_outcomes.push(SpawnOutcome::Failed(1, e)),
            }
        }
    } else {
        // Production path: spawn each worker concurrently via `__run-detached`
        // with readiness-pipe handoff (matching Go `internal/cli/parallel.go:99`),
        // so `run-<N>.log` is never opened/truncated before task lock acquisition.
        let signals_ref = signals.as_ref();
        let model = opts.model;
        let prompt = opts.prompt;
        let no_merge = opts.no_merge;
        let state_dir_ref = state_dir.as_path();
        std::thread::scope(|scope| {
            let handles: Vec<_> = numbers
                .iter()
                .map(|&n| {
                    scope.spawn(move || {
                        match start_detached_worker(
                            cwd,
                            env,
                            sig_env,
                            &[n],
                            model,
                            prompt,
                            None,
                            no_merge,
                            false,
                            signals_ref,
                        ) {
                            Ok((launch, Some(child))) => {
                                let lp = if launch.log.is_empty() {
                                    run_log_path(state_dir_ref, n)
                                } else {
                                    PathBuf::from(&launch.log)
                                };
                                let title = (!launch.title.is_empty()).then_some(launch.title);
                                SpawnOutcome::Started(child, lp, title)
                            }
                            Ok((_, None)) => SpawnOutcome::Failed(
                                1,
                                format!("parallel worker for task {n} detached unexpectedly"),
                            ),
                            Err(DetachedStartError::Interrupted(sig)) => {
                                SpawnOutcome::Interrupted(sig)
                            }
                            Err(DetachedStartError::Failed { code, message }) => {
                                SpawnOutcome::Failed(code, message)
                            }
                        }
                    })
                })
                .collect();
            for h in handles {
                spawn_outcomes.push(h.join().unwrap_or_else(|_| {
                    SpawnOutcome::Failed(1, "parallel worker startup thread panicked".to_string())
                }));
            }
        });
        for outcome in &spawn_outcomes {
            if let SpawnOutcome::Interrupted(sig) = outcome {
                interrupted_sig = Some(*sig);
                break;
            }
        }
    }

    if interrupted_sig.is_none() {
        interrupted_sig = signals
            .as_ref()
            .and_then(WatchSignalGuard::pending_stop_signal);
    }

    // If cancelled during startup, terminate any already-started workers and exit cleanly.
    if let Some(sig) = interrupted_sig {
        let mut started_workers = Vec::new();
        let mut handles = Vec::new();
        for outcome in spawn_outcomes {
            if let SpawnOutcome::Started(child, lp, _) = outcome {
                let worker = Arc::new(ManagedWorker::new(child.id(), lp));
                handles.push(spawn_worker_monitor(child, Arc::clone(&worker), None, None));
                started_workers.push(worker);
            }
        }
        terminate_all_workers(&started_workers, sig, opts.terminate_grace);
        for h in handles {
            let _ = h.join();
        }
        status_writer.finish(out, false, true);
        return Err(ParallelError::Interrupted(sig));
    }

    let started_count = spawn_outcomes
        .iter()
        .filter(|o| matches!(o, SpawnOutcome::Started(_, _, _)))
        .count();

    if started_count == 0 {
        let mut errs = Vec::new();
        let mut first_code: Option<i32> = None;
        for (i, outcome) in spawn_outcomes.into_iter().enumerate() {
            if let SpawnOutcome::Failed(code, msg) = outcome {
                if first_code.is_none() && code != 0 {
                    first_code = Some(code);
                }
                errs.push(prefix_task_error(&format_id(&prefix, numbers[i]), &msg));
            }
        }
        status_writer.finish(out, false, false);
        return Err(ParallelError::Exit {
            code: first_code.unwrap_or(1),
            message: errs.join("\n"),
        });
    }

    let (done_read_fd, done_write_fd) = match io::pipe() {
        Ok(pair) => pair,
        Err(e) => {
            let mut started_workers = Vec::new();
            let mut handles = Vec::new();
            for outcome in spawn_outcomes {
                if let SpawnOutcome::Started(child, lp, _) = outcome {
                    let worker = Arc::new(ManagedWorker::new(child.id(), lp));
                    handles.push(spawn_worker_monitor(child, Arc::clone(&worker), None, None));
                    started_workers.push(worker);
                }
            }
            terminate_all_workers(&started_workers, libc::SIGTERM, opts.terminate_grace);
            for h in handles {
                let _ = h.join();
            }
            status_writer.finish(out, false, false);
            return Err(ParallelError::Exit {
                code: 1,
                message: format!("create parallel completion pipe: {e}"),
            });
        }
    };

    enum WorkerSlot {
        Started(Arc<ManagedWorker>, Option<String>),
        StartFailed(i32, String),
    }

    let remaining = Arc::new(AtomicUsize::new(started_count));
    let done_writer = Arc::new(Mutex::new(Some(done_write_fd)));
    let mut slots: Vec<WorkerSlot> = Vec::with_capacity(numbers.len());
    let mut started_workers: Vec<Arc<ManagedWorker>> = Vec::with_capacity(started_count);
    let mut monitor_handles: Vec<std::thread::JoinHandle<()>> = Vec::with_capacity(started_count);
    let mut launched_scope: HashSet<usize> = HashSet::with_capacity(started_count);

    for (i, outcome) in spawn_outcomes.into_iter().enumerate() {
        match outcome {
            SpawnOutcome::Started(child, lp, launch_title) => {
                let worker = Arc::new(ManagedWorker::new(child.id(), lp));
                monitor_handles.push(spawn_worker_monitor(
                    child,
                    Arc::clone(&worker),
                    Some(Arc::clone(&remaining)),
                    Some(Arc::clone(&done_writer)),
                ));
                started_workers.push(Arc::clone(&worker));
                launched_scope.insert(numbers[i]);
                slots.push(WorkerSlot::Started(worker, launch_title));
            }
            SpawnOutcome::Failed(code, msg) => {
                slots.push(WorkerSlot::StartFailed(code, msg));
            }
            SpawnOutcome::Interrupted(sig) => {
                slots.push(WorkerSlot::StartFailed(
                    128 + sig,
                    format!("interrupted by {}", signal_name(sig)),
                ));
            }
        }
    }
    drop(done_writer);

    let mut watch_err: Option<String> = None;

    if opts.interactive_watch && remaining.load(Ordering::Acquire) > 0 {
        let cols_fallback = opts.presentation.columns;
        let done_fd = done_read_fd.as_raw_fd();
        match run_watch_engine(
            cwd,
            env,
            out,
            opts.presentation,
            StatusWriter::None,
            Some(launched_scope),
            SystemTime::now,
            || {
                let cols = terminal::columns_fd(libc::STDOUT_FILENO);
                if cols > 0 { cols } else { cols_fallback }
            },
            |dur| match signals {
                Some(ref guard) => guard.wait_with_done(Some(dur), Some(done_fd)),
                None => poll_done_fd(done_fd, Some(dur)),
            },
        ) {
            Ok(()) => {}
            Err(WatchError::Interrupted(sig)) => {
                interrupted_sig = Some(sig);
            }
            Err(WatchError::Message(e)) => {
                watch_err = Some(e);
            }
        }
    }

    // Always wait until every worker exits or a stop signal arrives, even if
    // non-interactive or if watch exited early due to BrokenPipe / error.
    if interrupted_sig.is_none() && remaining.load(Ordering::Acquire) > 0 {
        let done_fd = done_read_fd.as_raw_fd();
        loop {
            let ev = match signals {
                Some(ref guard) => guard.wait_with_done(None, Some(done_fd)),
                None => poll_done_fd(done_fd, None),
            };
            match ev {
                WatchWaitEvent::Done => break,
                WatchWaitEvent::Interrupted(sig) => {
                    interrupted_sig = Some(sig);
                    break;
                }
                WatchWaitEvent::Resized | WatchWaitEvent::Timeout => {
                    if remaining.load(Ordering::Acquire) == 0 {
                        break;
                    }
                }
            }
        }
    }

    if interrupted_sig.is_none() {
        interrupted_sig = signals
            .as_ref()
            .and_then(WatchSignalGuard::pending_stop_signal);
    }

    if let Some(sig) = interrupted_sig {
        terminate_all_workers(&started_workers, sig, opts.terminate_grace);
        for h in monitor_handles {
            let _ = h.join();
        }
        status_writer.finish(out, false, true);
        return Err(ParallelError::Interrupted(sig));
    }

    for h in monitor_handles {
        let _ = h.join();
    }

    let final_states = inspect_final_parallel_tasks(cwd, env, &state_dir, numbers);
    let p = opts.presentation;
    let mut batch_errs: Vec<String> = Vec::new();
    let mut first_exit_code: Option<i32> = None;

    if let Some(e) = watch_err {
        batch_errs.push(e);
    }

    for (i, &n) in numbers.iter().enumerate() {
        let id = format_id(&prefix, n);
        let final_entry = final_states.get(&n);
        let launch_title = match &slots[i] {
            WorkerSlot::Started(_, t) => t.as_deref(),
            WorkerSlot::StartFailed(_, _) => None,
        };
        let title = launch_title
            .or_else(|| {
                final_entry
                    .filter(|f| !f.title.is_empty())
                    .map(|f| f.title.as_str())
            })
            .or_else(|| titles.get(&n).map(String::as_str))
            .unwrap_or("");
        let final_status = final_entry.map(|f| f.status.as_str()).unwrap_or("");
        let final_reason = final_entry.map(|f| f.reason.as_str()).unwrap_or("");

        match &slots[i] {
            WorkerSlot::StartFailed(code, err_msg) => {
                if first_exit_code.is_none() && *code != 0 {
                    first_exit_code = Some(*code);
                }
                let _ = writeln!(
                    out,
                    "{}  {}  {}",
                    p.paint(&id, "4"),
                    p.paint("failed", "31"),
                    p.paint(title, "3"),
                );
                let _ = writeln!(out, "  {}", p.text(err_msg));
                batch_errs.push(prefix_task_error(&id, err_msg));
            }
            WorkerSlot::Started(worker, _) => {
                let wait_res = worker.take_result();
                let log_str = worker.log_path.to_string_lossy();
                if wait_res.is_err() || final_status == "blocked" {
                    let (display_status, outcome_word) = if final_status == "blocked" {
                        (p.status("blocked"), "blocked")
                    } else {
                        (p.paint("failed", "31"), "failed")
                    };
                    let _ = writeln!(
                        out,
                        "{}  {}  {}",
                        p.paint(&id, "4"),
                        display_status,
                        p.paint(title, "3"),
                    );
                    if !log_str.is_empty() {
                        let _ = writeln!(out, "  Log: {}", p.inline(&log_str));
                    }
                    if !final_reason.is_empty() {
                        for (idx, line) in p.text(final_reason).split('\n').enumerate() {
                            if idx == 0 {
                                let _ = writeln!(out, "  {line}");
                            } else {
                                let _ = writeln!(out, "{line}");
                            }
                        }
                    }
                    match wait_res {
                        Err((code, msg)) => {
                            if first_exit_code.is_none() && code != 0 {
                                first_exit_code = Some(code);
                            }
                            if !log_str.is_empty() {
                                batch_errs
                                    .push(format!("{id} {outcome_word} (log: {log_str}): {msg}"));
                            } else {
                                batch_errs.push(format!("{id} {outcome_word}: {msg}"));
                            }
                        }
                        Ok(()) => {
                            if !log_str.is_empty() {
                                batch_errs.push(format!("{id} needs attention (log: {log_str})"));
                            } else {
                                batch_errs.push(format!("{id} needs attention"));
                            }
                        }
                    }
                } else {
                    let display_status = match final_status {
                        "merged" | "done" | "closed" => final_status,
                        _ => "done",
                    };
                    let _ = writeln!(
                        out,
                        "{}  {}  {}",
                        p.paint(&id, "4"),
                        p.status(display_status),
                        p.paint(title, "3"),
                    );
                }
            }
        }
    }
    let _ = out.flush();

    if batch_errs.is_empty() {
        status_writer.finish(out, true, false);
        Ok(())
    } else {
        status_writer.finish(out, false, false);
        Err(ParallelError::Exit {
            code: first_exit_code.unwrap_or(1),
            message: batch_errs.join("\n"),
        })
    }
}

pub const WATCH_FAST_THRESHOLD: Duration = Duration::from_secs(30);
pub const WATCH_COMPACT_THRESHOLD: Duration = Duration::from_secs(120);
pub const WATCH_FAST_STEP: Duration = Duration::from_millis(100);
pub const WATCH_SLOW_STEP: Duration = Duration::from_secs(1);
pub const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(250);
pub const WATCH_IDLE_POLL_INTERVAL: Duration = Duration::from_secs(1);

pub const WATCH_ENTER: &str = "\x1b[?1049h\x1b[?25l";
pub const WATCH_LEAVE: &str = "\x1b[?25h\x1b[?1049l";

pub fn format_elapsed_duration(d: Duration) -> String {
    let total_secs = d.as_secs();
    if total_secs < WATCH_COMPACT_THRESHOLD.as_secs() {
        return format!("{total_secs}s");
    }
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}h{mins}m{secs}s")
    } else {
        format!("{mins}m{secs}s")
    }
}

pub fn format_activity_duration(d: Duration) -> String {
    if d < WATCH_FAST_THRESHOLD {
        let tenths = d.as_millis() / 100;
        return format!("{}.{}s", tenths / 10, tenths % 10);
    }
    format_elapsed_duration(d)
}

pub fn next_activity_step(age: Duration) -> Duration {
    if age < WATCH_FAST_THRESHOLD {
        let step_ns = WATCH_FAST_STEP.as_nanos();
        let rem = age.as_nanos() % step_ns;
        Duration::from_nanos((step_ns - rem) as u64)
    } else {
        let step_ns = WATCH_SLOW_STEP.as_nanos();
        let rem = age.as_nanos() % step_ns;
        Duration::from_nanos((step_ns - rem) as u64)
    }
}

pub fn next_elapsed_step(elapsed: Duration) -> Duration {
    let step_ns = WATCH_SLOW_STEP.as_nanos();
    let rem = elapsed.as_nanos() % step_ns;
    Duration::from_nanos((step_ns - rem) as u64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionKey {
    worktree: String,
    session_file: String,
    session_id: String,
}

struct TrackedSession {
    key: SessionKey,
    tracker: ActivityTracker,
}

/// Incremental per-task Pi session activity cache matching Go `sessionActivityCache`.
#[derive(Default)]
pub struct SessionActivityCache {
    sessions: HashMap<usize, TrackedSession>,
}

impl SessionActivityCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn poll(
        &mut self,
        number: usize,
        record: Option<&TaskSessionRecord>,
        now: SystemTime,
    ) -> Option<SessionActivity> {
        let Some(rec) = record else {
            self.sessions.remove(&number);
            return None;
        };
        if rec.session_file.is_empty() {
            self.sessions.remove(&number);
            return None;
        }
        let key = SessionKey {
            worktree: rec.worktree.clone(),
            session_file: rec.session_file.clone(),
            session_id: rec.session_id.clone().unwrap_or_default(),
        };
        if let Some(existing) = self.sessions.get_mut(&number) {
            if existing.key == key {
                if let Ok(act) = existing.tracker.poll_at(now) {
                    return act;
                }
            }
            self.sessions.remove(&number);
        }
        let file = open_validated_session(rec).ok().flatten()?;
        let mut tracker = ActivityTracker::new(file, PathBuf::from(&rec.session_file)).ok()?;
        let act = tracker.poll_at(now).ok()?;
        self.sessions
            .insert(number, TrackedSession { key, tracker });
        act
    }

    pub fn prune(&mut self, seen: &HashSet<usize>) {
        self.sessions.retain(|n, _| seen.contains(n));
    }

    pub fn close(&mut self) {
        self.sessions.clear();
    }
}

#[derive(Debug, Clone)]
pub struct WatchedTask {
    pub info: StatusTaskEntry,
    pub activity: Option<SessionActivity>,
    pub elapsed: Duration,
    pub started_at: Option<SystemTime>,
    pub has_elapsed: bool,
    pub ticking: bool,
}

impl WatchedTask {
    pub fn elapsed_at(&self, now: SystemTime) -> Duration {
        let mut d = self.elapsed;
        if self.ticking {
            if let Some(started) = self.started_at {
                if let Ok(delta) = now.duration_since(started) {
                    d = d.saturating_add(delta);
                }
            }
        }
        d
    }
}

#[derive(Debug, Clone, Default)]
pub struct WatchSnapshot {
    pub tasks: Vec<WatchedTask>,
    pub merging: bool,
    pub err: Option<String>,
}

pub fn watch_snapshot_idle(snapshot: &WatchSnapshot) -> bool {
    snapshot.err.is_none() && !snapshot.merging && snapshot.tasks.is_empty()
}

pub fn watch_state_interval(snapshot: &WatchSnapshot) -> Duration {
    if watch_snapshot_idle(snapshot) {
        WATCH_IDLE_POLL_INTERVAL
    } else {
        WATCH_POLL_INTERVAL
    }
}

pub fn next_watch_wait(snapshot: &WatchSnapshot, now: SystemTime) -> (Duration, bool) {
    let mut wait = watch_state_interval(snapshot);
    let mut poll_on_wake = true;
    for task in &snapshot.tasks {
        if let Some(ref act) = task.activity {
            let age = now.duration_since(act.at).unwrap_or(Duration::ZERO);
            let step = next_activity_step(age);
            if step < wait {
                wait = step;
                poll_on_wake = false;
            }
        }
        if task.ticking {
            let step = next_elapsed_step(task.elapsed_at(now));
            if step < wait {
                wait = step;
                poll_on_wake = false;
            }
        }
    }
    (wait, poll_on_wake)
}

pub fn render_watch_lines(
    p: Presentation,
    home: &HomeAbbreviator,
    prefix: &str,
    columns: usize,
    snapshot: &WatchSnapshot,
    now: SystemTime,
) -> Vec<String> {
    let mut lines = Vec::new();
    if snapshot.merging {
        lines.push(p.label("A local merge operation is in progress.", "🔄", "1;36"));
    }
    for task in &snapshot.tasks {
        let mut status = p.status(&task.info.status);
        let mut meta = Vec::new();
        if task.has_elapsed {
            meta.push(format_elapsed_duration(task.elapsed_at(now)));
        }
        if let Some(pid) = task.info.pid.filter(|&pid| pid > 0) {
            meta.push(format!("pid {pid}"));
        }
        if !meta.is_empty() {
            status = format!("{status} ({})", meta.join(", "));
        }
        let mut headline = format!(
            "{}  {}",
            p.paint(&format_id(prefix, task.info.number), "4"),
            status
        );
        let mut title = p.inline(&task.info.title);
        if columns > 0 {
            let avail = columns as isize
                - terminal::display_width(&terminal::plain(&headline)) as isize
                - 2;
            title = terminal::ellipsize(&title, avail);
        }
        if !title.is_empty() {
            headline.push_str("  ");
            headline.push_str(&p.paint(&title, "3"));
        }
        lines.push(headline);
        if let Some(ref wt) = task.info.worktree {
            if !wt.is_empty() {
                lines.push(format!("  Checkout: {}", p.inline(&home.abbreviate(wt))));
            }
        }
        if let Some(ref sess) = task.info.session {
            if !sess.is_empty() {
                lines.push(format!("  Session: {}", p.inline(&home.abbreviate(sess))));
            }
        }
        if let Some(ref act) = task.activity {
            let age = now.duration_since(act.at).unwrap_or(Duration::ZERO);
            let line_prefix = format!("  Last activity ({}): ", format_activity_duration(age));
            let mut desc = p.inline(&act.description);
            if columns > 0 {
                let avail = columns as isize - terminal::display_width(&line_prefix) as isize;
                desc = terminal::ellipsize(&desc, avail);
            }
            lines.push(format!("{line_prefix}{desc}"));
        }
        if let Some(ref reason) = task.info.reason {
            if !reason.is_empty() {
                for (i, line) in p.text(reason).split('\n').enumerate() {
                    if i == 0 {
                        lines.push(format!("  {line}"));
                    } else {
                        lines.push(line.to_owned());
                    }
                }
            }
        }
    }
    if snapshot.err.is_none() && !snapshot.merging && snapshot.tasks.is_empty() {
        lines.push("No active runs, merges or blocked tasks.".to_string());
    }
    if let Some(ref err) = snapshot.err {
        for (i, line) in p.text(err).split('\n').enumerate() {
            if i == 0 {
                lines.push(format!("{} {line}", p.paint("Error:", "1;31")));
            } else {
                lines.push(line.to_owned());
            }
        }
    }
    lines
}

pub fn format_watch_frame(lines: &[String]) -> String {
    let mut out = String::from("\x1b[?2026h\x1b[H");
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
        out.push_str("\x1b[K");
    }
    out.push_str("\x1b[J\x1b[?2026l");
    out
}

/// Tracks OSC 7501 `ProgramStatus` transitions for `tasks status --watch`,
/// matching Go `watchProgramStatus` in `internal/cli/status_watch.go`.
pub struct WatchProgramStatus {
    busy: bool,
    active_tasks: HashSet<usize>,
}

impl Default for WatchProgramStatus {
    fn default() -> Self {
        Self::new()
    }
}

impl WatchProgramStatus {
    pub fn new() -> Self {
        Self {
            busy: false,
            active_tasks: HashSet::new(),
        }
    }

    pub fn observe(
        &mut self,
        snapshot: &WatchSnapshot,
        status: &mut ProgramStatus,
        out: &mut dyn Write,
    ) {
        let mut has_active = false;
        for t in &snapshot.tasks {
            if t.info.status == "active" {
                has_active = true;
                self.active_tasks.insert(t.info.number);
            }
        }
        if has_active || snapshot.merging {
            self.busy = true;
            status.working(out);
            return;
        }
        if !self.busy {
            return;
        }
        self.busy = false;
        let mut failed = snapshot.err.is_some();
        if !failed {
            for t in &snapshot.tasks {
                if t.info.status == "blocked" && self.active_tasks.contains(&t.info.number) {
                    failed = true;
                    break;
                }
            }
        }
        self.active_tasks.clear();
        if failed {
            status.error(out);
        } else {
            status.done(out);
        }
    }

    pub fn close(&mut self, status: &mut ProgramStatus, out: &mut dyn Write) {
        status.clear(out);
    }
}

/// Cached state collector for `tasks status --watch` (lock probes + session
/// activity trackers). When `scope` is `Some`, includes only tasks in `scope`
/// and keeps completed tasks visible until the watch ends (used by
/// `tasks run --parallel`).
pub struct WatchStateCollector {
    state_dir: PathBuf,
    scope: Option<HashSet<usize>>,
    locks: LockProbeCache,
    sessions: SessionActivityCache,
}

impl WatchStateCollector {
    pub fn new(state_dir: PathBuf) -> Self {
        Self::with_scope(state_dir, None)
    }

    pub fn with_scope(state_dir: PathBuf, scope: Option<HashSet<usize>>) -> Self {
        Self {
            state_dir,
            scope,
            locks: LockProbeCache::new(),
            sessions: SessionActivityCache::new(),
        }
    }

    pub fn collect(
        &mut self,
        store: Option<&TaskStore<'_>>,
        inspect_err: Option<String>,
        now: SystemTime,
    ) -> WatchSnapshot {
        let activity_state = ActivityState::read(&self.state_dir);
        let mut seen_locks = HashSet::new();
        let mut errors: Vec<String> = inspect_err.into_iter().collect();
        let mut merging = false;

        if activity_state.has("merge.lock") {
            let merge_lock = self.state_dir.join("merge.lock");
            seen_locks.insert(merge_lock.clone());
            match self.locks.held(&merge_lock) {
                Ok(held) => merging = held,
                Err(e) => errors.push(e.to_string()),
            }
        }

        let Some(store) = store else {
            self.locks.prune(&seen_locks);
            self.sessions.prune(&HashSet::new());
            return WatchSnapshot {
                tasks: Vec::new(),
                merging,
                err: join_errors(errors),
            };
        };

        let scanned = match store.scan_with_errors(false, false) {
            Ok(res) => {
                errors.extend(res.errors);
                res.tasks
            }
            Err(e) => {
                errors.push(e);
                Vec::new()
            }
        };

        let mut seen_sessions = HashSet::new();
        let mut tasks = Vec::new();
        for task in scanned {
            if let Some(ref scope) = self.scope {
                if !scope.contains(&task.number) {
                    continue;
                }
            }
            let described =
                match describe_task_activity_with_probe(&activity_state, &task, false, |p| {
                    seen_locks.insert(p.to_path_buf());
                    self.locks.held(p).map_err(|e| e.to_string())
                }) {
                    Ok(d) => d,
                    Err(e) => {
                        errors.push(e);
                        continue;
                    }
                };
            if self.scope.is_none() && !matches!(described.status.as_str(), "active" | "blocked") {
                continue;
            }
            let act = if matches!(described.status.as_str(), "active" | "blocked") {
                seen_sessions.insert(task.number);
                self.sessions
                    .poll(task.number, described.record.as_ref(), now)
            } else {
                None
            };
            let mut watched = WatchedTask {
                info: StatusTaskEntry {
                    number: task.number,
                    title: task.title,
                    status: described.status,
                    pid: described.pid,
                    worktree: described.worktree,
                    session: described.session,
                    reason: described.reason,
                },
                activity: act,
                elapsed: Duration::ZERO,
                started_at: None,
                has_elapsed: false,
                ticking: false,
            };
            if let Some(ref record) = described.record {
                let started_at = parse_rfc3339_system_time(&record.started_at);
                match (described.live, started_at) {
                    (true, Some(started)) => {
                        watched.elapsed = record.elapsed_duration();
                        watched.started_at = Some(started);
                        watched.has_elapsed = true;
                        watched.ticking = true;
                    }
                    (false, Some(started)) => {
                        let mut elapsed = record.elapsed_duration();
                        if let Some(ref a) = watched.activity {
                            if let Ok(delta) = a.at.duration_since(started) {
                                elapsed = elapsed.saturating_add(delta);
                            }
                        }
                        watched.elapsed = elapsed;
                        watched.has_elapsed = true;
                    }
                    (_, None) if record.elapsed_ms.is_some() => {
                        watched.elapsed = record.elapsed_duration();
                        watched.has_elapsed = true;
                    }
                    _ => {}
                }
            }
            tasks.push(watched);
        }

        self.locks.prune(&seen_locks);
        self.sessions.prune(&seen_sessions);
        WatchSnapshot {
            tasks,
            merging,
            err: join_errors(errors),
        }
    }

    pub fn close(&mut self) {
        self.locks.close();
        self.sessions.close();
    }
}

fn join_errors(errors: Vec<String>) -> Option<String> {
    if errors.is_empty() {
        None
    } else {
        Some(errors.join("\n"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchError {
    Interrupted(i32),
    Message(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchWaitEvent {
    Timeout,
    Resized,
    Interrupted(i32),
    Done,
}

struct WatchSignalGuard {
    inner: WatchSignals,
}

impl WatchSignalGuard {
    fn install() -> Result<Self, String> {
        let inner =
            WatchSignals::install().map_err(|e| format!("install watch signal handlers: {e}"))?;
        Ok(Self { inner })
    }

    fn stop_read_fd(&self) -> i32 {
        self.inner.stop_read_fd()
    }

    fn pending_stop_signal(&self) -> Option<i32> {
        self.inner.pending_stop_signal()
    }

    fn drain_stale_stop_wake(&self) -> Option<i32> {
        self.inner.drain_stale_stop_wake()
    }

    fn check_pending(&self) -> Option<WatchWaitEvent> {
        if let Some(sig) = self.pending_stop_signal() {
            return Some(WatchWaitEvent::Interrupted(sig));
        }
        if self.inner.take_pending_winch() {
            return Some(WatchWaitEvent::Resized);
        }
        None
    }

    fn wait(&self, dur: Duration) -> WatchWaitEvent {
        self.wait_with_done(Some(dur), None)
    }

    fn wait_with_done(&self, dur: Option<Duration>, done_fd: Option<i32>) -> WatchWaitEvent {
        if let Some(ev) = self.check_pending() {
            if matches!(ev, WatchWaitEvent::Resized) {
                self.inner.drain_winch();
            }
            return ev;
        }
        let deadline = dur.map(|d| Instant::now() + d);
        loop {
            let timeout_ms = match deadline {
                Some(dl) => {
                    let remaining = dl.saturating_duration_since(Instant::now());
                    remaining.as_millis().min(i32::MAX as u128) as libc::c_int
                }
                None => -1,
            };
            let mut pfds = [
                libc::pollfd {
                    fd: self.inner.stop_read_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.inner.winch_read_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: done_fd.unwrap_or(-1),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let nfds: libc::nfds_t = if done_fd.is_some() { 3 } else { 2 };
            // SAFETY: `pfds` is a valid 3-element `libc::pollfd` array and
            // `nfds` is `2` or `3` (`<= pfds.len()`); the signal pipe FDs are
            // process-lifetime open descriptors and `done_fd` (when present)
            // stays open across the call.
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
            if pfds[1].revents != 0 {
                self.inner.drain_winch();
            }
            if let Some(ev) = self.check_pending() {
                return ev;
            }
            if pfds[0].revents != 0 {
                if let Some(sig) = self.drain_stale_stop_wake() {
                    return WatchWaitEvent::Interrupted(sig);
                }
            }
            if done_fd.is_some() && pfds[2].revents != 0 {
                return WatchWaitEvent::Done;
            }
            if rc == 0 || deadline.is_some_and(|dl| Instant::now() >= dl) {
                return WatchWaitEvent::Timeout;
            }
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return WatchWaitEvent::Timeout;
            }
        }
    }
}

enum StatusWriter<'a> {
    None,
    SameAsOut(&'a mut ProgramStatus),
    Separate(&'a mut ProgramStatus, &'a mut dyn Write),
}

impl StatusWriter<'_> {
    fn working(&mut self, out: &mut dyn Write) {
        match self {
            StatusWriter::None => {}
            StatusWriter::SameAsOut(ps) => ps.working(out),
            StatusWriter::Separate(ps, sink) => ps.working(*sink),
        }
    }

    fn finish(&mut self, out: &mut dyn Write, ok: bool, cancelled: bool) {
        match self {
            StatusWriter::None => {}
            StatusWriter::SameAsOut(ps) => ps.finish(out, ok, cancelled),
            StatusWriter::Separate(ps, sink) => ps.finish(*sink, ok, cancelled),
        }
    }
}

fn write_watch_bytes(out: &mut dyn Write, data: &str) -> Result<bool, WatchError> {
    match out.write_all(data.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(WatchError::Message(e.to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_watch_engine<FNow, FCols, FWait>(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    presentation: Presentation,
    mut status_writer: StatusWriter<'_>,
    scope: Option<HashSet<usize>>,
    mut now_fn: FNow,
    mut columns_fn: FCols,
    mut wait_fn: FWait,
) -> Result<(), WatchError>
where
    FNow: FnMut() -> SystemTime,
    FCols: FnMut() -> usize,
    FWait: FnMut(Duration) -> WatchWaitEvent,
{
    let initial_opened =
        open_fail_closed(cwd, env, &OpenHooks::default()).map_err(WatchError::Message)?;
    let initial_store = TaskStore::open(&initial_opened, env).map_err(WatchError::Message)?;
    let prefix = initial_store.config.prefix.clone();
    let state_dir = repo_state_dir(&initial_opened.common_dir);

    if !write_watch_bytes(out, WATCH_ENTER)? {
        return Ok(());
    }

    let home = HomeAbbreviator::new(env.home.as_deref());
    let mut status_tracker = WatchProgramStatus::new();
    let mut collector = WatchStateCollector::with_scope(state_dir, scope);

    let mut initial_opened = Some(initial_opened);
    let mut last_frame = String::new();
    let mut snapshot = WatchSnapshot::default();
    let mut last_poll = UNIX_EPOCH_FALLBACK;
    let mut first = true;
    let mut poll_due = true;
    let mut force_redraw = false;

    let loop_res = (|| -> Result<(), WatchError> {
        loop {
            let now = now_fn();
            let elapsed_since_poll = now.duration_since(last_poll).unwrap_or(Duration::ZERO);
            let mut polled = false;
            if first || poll_due || elapsed_since_poll >= watch_state_interval(&snapshot) {
                if first {
                    first = false;
                    let opened = initial_opened.take().unwrap();
                    match TaskStore::open(&opened, env) {
                        Ok(store) => {
                            snapshot = collector.collect(Some(&store), None, now);
                        }
                        Err(e) => {
                            snapshot = collector.collect(None, Some(e), now);
                        }
                    }
                } else {
                    match open_fail_closed(cwd, env, &OpenHooks::default()) {
                        Ok(opened) => match TaskStore::open(&opened, env) {
                            Ok(store) => {
                                snapshot = collector.collect(Some(&store), None, now);
                            }
                            Err(e) => {
                                snapshot = collector.collect(None, Some(e), now);
                            }
                        },
                        Err(e) => {
                            snapshot = collector.collect(None, Some(e), now);
                        }
                    }
                }
                last_poll = now;
                polled = true;
            }

            let columns = columns_fn();
            let frame = format_watch_frame(&render_watch_lines(
                presentation,
                &home,
                &prefix,
                columns,
                &snapshot,
                now,
            ));
            if force_redraw || frame != last_frame {
                if !write_watch_bytes(out, &frame)? {
                    return Ok(());
                }
                last_frame = frame;
                force_redraw = false;
            }

            if polled {
                match status_writer {
                    StatusWriter::None => {}
                    StatusWriter::SameAsOut(ref mut ps) => {
                        status_tracker.observe(&snapshot, ps, out);
                    }
                    StatusWriter::Separate(ref mut ps, ref mut ps_out) => {
                        status_tracker.observe(&snapshot, ps, *ps_out);
                    }
                }
            }

            let (wait, wake_for_poll) = next_watch_wait(&snapshot, now);
            poll_due = wake_for_poll;
            match wait_fn(wait) {
                WatchWaitEvent::Timeout => {}
                WatchWaitEvent::Resized => {
                    poll_due = false;
                    force_redraw = true;
                }
                WatchWaitEvent::Interrupted(sig) => {
                    return Err(WatchError::Interrupted(sig));
                }
                WatchWaitEvent::Done => {
                    return Ok(());
                }
            }
        }
    })();

    collector.close();
    // Match Go's defer LIFO order: clear OSC 7501 status first, then leave alt-screen.
    match status_writer {
        StatusWriter::None => {}
        StatusWriter::SameAsOut(ps) => {
            status_tracker.close(ps, out);
        }
        StatusWriter::Separate(ps, ps_out) => {
            status_tracker.close(ps, ps_out);
        }
    }
    let _ = write_watch_bytes(out, WATCH_LEAVE);
    loop_res
}

const UNIX_EPOCH_FALLBACK: SystemTime = SystemTime::UNIX_EPOCH;

/// Interactive `tasks status --watch` entrypoint installing SIGINT/SIGTERM/SIGWINCH
/// handlers, using dynamic terminal width and OSC 7501 status on `out`.
pub fn watch_status_interactive(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    presentation: Presentation,
    program_status: Option<&mut ProgramStatus>,
) -> Result<(), WatchError> {
    let signals = WatchSignalGuard::install().map_err(WatchError::Message)?;
    let status_writer = match program_status {
        Some(ps) => StatusWriter::SameAsOut(ps),
        None => StatusWriter::None,
    };
    run_watch_engine(
        cwd,
        env,
        out,
        presentation,
        status_writer,
        None,
        SystemTime::now,
        || {
            let cols = terminal::columns_fd(libc::STDOUT_FILENO);
            if cols > 0 { cols } else { presentation.columns }
        },
        |wait| signals.wait(wait),
    )
}

/// Deterministic `tasks status --watch` driver for testing with injectable clock,
/// columns, presentation, and wait hook (no process-wide signal handlers).
#[allow(clippy::too_many_arguments)]
pub fn watch_status_with_clock<FNow, FWait>(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    presentation: Presentation,
    columns: usize,
    program_status: Option<&mut ProgramStatus>,
    now_fn: FNow,
    wait_fn: FWait,
) -> Result<(), WatchError>
where
    FNow: FnMut() -> SystemTime,
    FWait: FnMut(Duration) -> WatchWaitEvent,
{
    watch_status_scoped_with_clock(
        cwd,
        env,
        out,
        presentation,
        columns,
        program_status,
        None,
        now_fn,
        wait_fn,
    )
}

/// Deterministic scoped watch driver for testing `tasks run --parallel` watch
/// rendering with an injectable clock and wait hook.
#[allow(clippy::too_many_arguments)]
pub fn watch_status_scoped_with_clock<FNow, FWait>(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    presentation: Presentation,
    columns: usize,
    program_status: Option<&mut ProgramStatus>,
    scope: Option<HashSet<usize>>,
    now_fn: FNow,
    wait_fn: FWait,
) -> Result<(), WatchError>
where
    FNow: FnMut() -> SystemTime,
    FWait: FnMut(Duration) -> WatchWaitEvent,
{
    let status_writer = match program_status {
        Some(ps) => StatusWriter::SameAsOut(ps),
        None => StatusWriter::None,
    };
    run_watch_engine(
        cwd,
        env,
        out,
        presentation,
        status_writer,
        scope,
        now_fn,
        || columns,
        wait_fn,
    )
}

/// Bounded `tasks status --watch` helper (for tests) rendering synchronized
/// Go-parity watch frames.
pub fn watch_status_loop(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    poll_interval: Duration,
    max_ticks: Option<usize>,
) -> Result<(), String> {
    watch_status_loop_with_status(cwd, env, out, poll_interval, max_ticks, None)
}

/// Bounded `tasks status --watch` helper with optional separate OSC 7501 status
/// sink.
pub fn watch_status_loop_with_status(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    poll_interval: Duration,
    max_ticks: Option<usize>,
    status_sink: Option<(&mut ProgramStatus, &mut dyn Write)>,
) -> Result<(), String> {
    let mut ticks = 0usize;
    let status_writer = match status_sink {
        Some((ps, ps_out)) => StatusWriter::Separate(ps, ps_out),
        None => StatusWriter::None,
    };
    let res = run_watch_engine(
        cwd,
        env,
        out,
        Presentation {
            interactive: true,
            styled: false,
            columns: 80,
        },
        status_writer,
        None,
        SystemTime::now,
        || 80,
        |_| {
            ticks += 1;
            if let Some(limit) = max_ticks {
                if ticks >= limit {
                    return WatchWaitEvent::Done;
                }
            }
            if !poll_interval.is_zero() {
                std::thread::sleep(poll_interval);
            }
            WatchWaitEvent::Timeout
        },
    );
    match res {
        Ok(()) | Err(WatchError::Interrupted(_)) => Ok(()),
        Err(WatchError::Message(e)) => Err(e),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSessionRecord {
    pub worktree: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_file: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

impl TaskSessionRecord {
    pub fn elapsed_duration(&self) -> Duration {
        match self.elapsed_ms {
            Some(ms) if ms > 0 => Duration::from_millis(ms as u64),
            _ => Duration::ZERO,
        }
    }

    pub fn set_elapsed_duration(&mut self, d: Duration) {
        let ms = d.as_millis().min(i64::MAX as u128) as i64;
        self.elapsed_ms = Some(ms);
    }

    pub fn start_run(&mut self, at: SystemTime) {
        self.started_at = format_utc_rfc3339_nano(at);
        self.pid = Some(std::process::id());
    }

    pub fn finish_run(&mut self, at: SystemTime) {
        let started = parse_rfc3339_system_time(&self.started_at);
        self.started_at.clear();
        self.pid = None;
        if let Some(started_at) = started {
            let delta = at.duration_since(started_at).unwrap_or(Duration::ZERO);
            let total = self.elapsed_duration().saturating_add(delta);
            self.set_elapsed_duration(total);
        }
    }
}

pub fn run_lock_path(state_dir: &Path, number: usize) -> PathBuf {
    state_dir.join(format!("run-{number}.lock"))
}

/// Return the task-wide operation lock path `<state_dir>/<prefix_lower>-<N>.lock`,
/// using `task-run-<N>.lock` when the repository prefix is `RUN` so it does not
/// collide with `run-<N>.lock` (matching Go `internal/cli/worktrees.go:351-360`).
pub fn task_lock_path(state_dir: &Path, prefix: &str, number: usize) -> PathBuf {
    let name = format!("{}-{number}.lock", prefix.to_ascii_lowercase());
    let path = state_dir.join(&name);
    if path == run_lock_path(state_dir, number) {
        return state_dir.join(format!("task-{name}"));
    }
    path
}

/// Format a busy task lock error matching Go `internal/cli/worktrees.go:366-372`:
/// `<ID> already has a running agent or task operation` (appending `: <worktree>`
/// when a saved checkout is known).
pub fn task_lock_busy_error(state_dir: &Path, prefix: &str, number: usize) -> String {
    let id = format_id(prefix, number);
    if let Ok(Some(saved)) = read_task_session(state_dir, number) {
        if !saved.worktree.is_empty() {
            return format!(
                "{id} already has a running agent or task operation: {}",
                saved.worktree
            );
        }
    }
    format!("{id} already has a running agent or task operation")
}

/// Probe whether the task lock for `(prefix, number)` is currently held
/// without acquiring or creating the lock file (matching Go `checkTasksUnlocked`).
pub fn check_task_unlocked(state_dir: &Path, prefix: &str, number: usize) -> Result<(), String> {
    if !validate_existing_state_dir(state_dir)? {
        return Ok(());
    }
    let path = task_lock_path(state_dir, prefix, number);
    let held = probe_lock_held(&path).map_err(|e| e.to_string())?;
    if held {
        return Err(task_lock_busy_error(state_dir, prefix, number));
    }
    Ok(())
}

/// Acquire the exclusive task operation lock for `(prefix, number)`, formatting
/// contention with [`task_lock_busy_error`] (matching Go `internal/cli/worktrees.go:374-380`).
pub fn acquire_task_lock(
    state_dir: &Path,
    prefix: &str,
    number: usize,
) -> Result<StateLock, String> {
    let path = task_lock_path(state_dir, prefix, number);
    StateLock::try_exclusive(&path).map_err(|e| match e {
        LockError::Busy => task_lock_busy_error(state_dir, prefix, number),
        LockError::Io(msg) => msg,
    })
}

fn active_lock_path(
    state_dir: &Path,
    prefix: &str,
    number: usize,
    saved: Option<&TaskSessionRecord>,
) -> PathBuf {
    if let Some(rec) = saved {
        if rec.branch.is_empty() {
            // Older launchers only held the task-wide lifetime lock.
            return task_lock_path(state_dir, prefix, number);
        }
    }
    run_lock_path(state_dir, number)
}

pub fn checkout_session_path(state_dir: &Path, worktree: &str, branch: &str) -> PathBuf {
    use std::fmt::Write as _;
    let mut payload = Vec::with_capacity(worktree.len() + 1 + branch.len());
    payload.extend_from_slice(worktree.as_bytes());
    payload.push(0);
    payload.extend_from_slice(branch.as_bytes());
    let digest = sha256(&payload);
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    state_dir.join(format!("checkout-{hex}.json"))
}

pub fn write_task_session(
    state_dir: &Path,
    number: usize,
    record: &TaskSessionRecord,
) -> Result<(), String> {
    let mut rec_bytes = serde_json::to_vec(record).map_err(|e| e.to_string())?;
    rec_bytes.push(b'\n');
    let mut batch = DurableBatch::default();
    if !record.session_file.is_empty() && !record.branch.is_empty() {
        batch.atomic_write(
            &checkout_session_path(state_dir, &record.worktree, &record.branch),
            &rec_bytes,
        )?;
    }
    batch.atomic_write(&claim_path(state_dir, number), &rec_bytes)?;
    batch.sync_directories()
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
            if !Path::new(&rec.worktree).is_absolute()
                || (!rec.session_file.is_empty() && !Path::new(&rec.session_file).is_absolute())
            {
                return Err(format!(
                    "invalid saved checkout or session in claim-{number}.json"
                ));
            }
            Ok(Some(rec))
        }
        Err(crate::safe_fs::SafeFsError::NotFound) => Ok(None),
        Err(e) => Err(format!("read {}: {e}", p.display())),
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn json_escape_ascii_go(s: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        let cp = c as u32;
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if cp < 0x20 => {
                let _ = write!(out, "\\u{cp:04x}");
            }
            _ if cp <= 0x7f => out.push(c),
            _ if cp <= 0xffff => {
                let _ = write!(out, "\\u{cp:04x}");
            }
            _ => {
                let mut pair = [0u16; 2];
                for unit in c.encode_utf16(&mut pair) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
    out
}

/// Path to the legacy `session-<sha256>.launch` pointer file matching Go
/// `internal/cli/task_session.go:legacySession`.
pub fn legacy_session_launch_path(state_dir: &Path, worktree: &str, number: usize) -> PathBuf {
    use std::fmt::Write as _;
    let payload = format!("[{}, {number}]", json_escape_ascii_go(worktree));
    let digest = sha256(payload.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    state_dir.join(format!("session-{hex}.launch"))
}

/// Read the legacy `session-<sha256>.launch` pointer file when `claim-<N>.json`
/// is absent or lacks `session_file` (matching Go `legacySession`).
pub fn legacy_session(
    state_dir: &Path,
    worktree: &str,
    number: usize,
) -> Result<Option<String>, String> {
    let launch_path = legacy_session_launch_path(state_dir, worktree, number);
    let bytes = match read_bounded_regular_file(&launch_path, true, 64 << 10) {
        Ok((bytes, _)) => bytes,
        Err(crate::safe_fs::SafeFsError::NotFound) => return Ok(None),
        Err(e) => return Err(format!("read {}: {e}", launch_path.display())),
    };
    let text =
        std::str::from_utf8(&bytes).map_err(|_| "invalid saved task session path".to_string())?;
    let trimmed = text.trim();
    let p = Path::new(trimmed);
    let sessions_dir = lexically_clean(&state_dir.join("sessions"));
    let cleaned = lexically_clean(p);
    if trimmed.is_empty()
        || !p.is_absolute()
        || trimmed.ends_with('/')
        || cleaned.parent() != Some(sessions_dir.as_path())
    {
        return Err("invalid saved task session path".to_string());
    }
    Ok(Some(trimmed.to_owned()))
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

/// Reuse an existing valid Pi session from `claim-<N>.json` (or the
/// `checkout-<sha256(worktree\0branch)>.json` fallback), or initialize a new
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

    let mut record = TaskSessionRecord {
        worktree: wt_str.clone(),
        branch: branch.to_owned(),
        ..Default::default()
    };

    let prior = match read_task_session(state_dir, number)? {
        Some(saved)
            if saved.worktree == wt_str && (saved.branch.is_empty() || saved.branch == branch) =>
        {
            Some(saved)
        }
        _ => {
            let fallback_path = checkout_session_path(state_dir, &wt_str, branch);
            match read_bounded_regular_file(&fallback_path, true, 64 << 10) {
                Ok((bytes, _)) => {
                    let previous: TaskSessionRecord = serde_json::from_slice(&bytes)
                        .map_err(|e| format!("parse {}: {e}", fallback_path.display()))?;
                    if previous.worktree != wt_str
                        || previous.branch != branch
                        || !Path::new(&previous.session_file).is_absolute()
                    {
                        return Err(
                            "saved session identifies a different task checkout".to_string()
                        );
                    }
                    Some(previous)
                }
                Err(crate::safe_fs::SafeFsError::NotFound) => None,
                Err(e) => return Err(format!("read {}: {e}", fallback_path.display())),
            }
        }
    };

    let mut crashed_start = None;
    if let Some(prior) = prior {
        if prior.elapsed_ms.is_some() {
            record.set_elapsed_duration(prior.elapsed_duration());
        }
        crashed_start = parse_rfc3339_system_time(&prior.started_at);
        record.session_file = prior.session_file;
        record.session_id = prior.session_id;
    }

    if record.session_file.is_empty() {
        if let Some(legacy_path) = legacy_session(state_dir, &wt_str, number)? {
            record.session_file = legacy_path;
        }
    }

    if !record.session_file.is_empty() {
        match open_validated_session(&record) {
            Ok(Some(file)) => {
                if let Some(started) = crashed_start {
                    let mut segment = Duration::ZERO;
                    if let Ok(mut tracker) =
                        ActivityTracker::new(file, PathBuf::from(&record.session_file))
                    {
                        if let Ok(Some(act)) = tracker.poll_at(SystemTime::UNIX_EPOCH) {
                            if let Ok(delta) = act.at.duration_since(started) {
                                segment = delta;
                            }
                        }
                    }
                    let total = record.elapsed_duration().saturating_add(segment);
                    record.set_elapsed_duration(total);
                }
                return Ok(record);
            }
            Ok(None) => {}
            Err(e) => return Err(format!("open saved Pi session: {e}")),
        }
    }

    if crashed_start.is_some() {
        let d = record.elapsed_duration();
        record.set_elapsed_duration(d);
    }

    let sessions_dir = pi_sessions_dir(scope, home)?;
    fs::create_dir_all(&sessions_dir)
        .map_err(|e| format!("create Pi sessions dir {}: {e}", sessions_dir.display()))?;
    let dir_meta = fs::symlink_metadata(&sessions_dir)
        .map_err(|e| format!("inspect Pi sessions dir {}: {e}", sessions_dir.display()))?;
    if !dir_meta.file_type().is_dir() {
        return Err(format!(
            "session directory is not a real directory: {}",
            sessions_dir.display()
        ));
    }
    let id = generate_uuid_v4()?;
    let session_file = sessions_dir.join(format!("{id}.jsonl"));
    let header = serde_json::json!({
        "type": "session",
        "version": 3,
        "id": id,
        "cwd": wt_str,
        "timestamp": format_utc_rfc3339_nano(SystemTime::now()),
    });
    let mut line = serde_json::to_string(&header).map_err(|e| e.to_string())?;
    line.push('\n');
    atomic_write(&session_file, line.as_bytes())?;

    record.session_id = Some(id);
    record.session_file = session_file.to_string_lossy().into_owned();
    write_task_session(state_dir, number, &record)?;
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
    err: &mut dyn Write,
    out_pres: Presentation,
    err_pres: Presentation,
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
        out,
        err,
        out_pres,
        err_pres,
        None,
        None,
    )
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

    // Read and validate the task BEFORE checking `pi` on PATH (matching Go launch.go).
    let task = store.read_working(number)?;
    let original_status = task.status.clone();
    let id = task.id();
    let default_target = store.config.default_target_branch.clone();
    let topic = resolve_task_destination(&task, &default_target)?;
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
            let branch = source.head.branch.unwrap_or_else(|| task_branch_name(&id));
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
            let branch = head.branch.clone().unwrap_or_else(|| task_branch_name(&id));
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
                    store.commit_status_for_topic(number, &original_status, None, None, sig_env)?;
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
        store.commit_status_for_topic(number, "closed", Some(&note), None, sig_env)?;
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
        store.commit_status_for_topic(number, "done", None, None, sig_env)?;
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

// ---------------------------------------------------------------------------
// Status report & Cleanup preview/apply
// ---------------------------------------------------------------------------

/// Abbreviates runtime `$HOME` (and its symlink-resolved canonical target) to
/// `~` for human-readable output, matching Go `homeAbbreviator` in
/// `internal/cli/status.go`.
#[derive(Debug, Clone, Default)]
pub struct HomeAbbreviator {
    prefixes: Vec<String>,
}

impl HomeAbbreviator {
    pub fn new(home: Option<&Path>) -> Self {
        let mut prefixes = Vec::new();
        let add = |prefixes: &mut Vec<String>, dir: &Path| {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                return;
            }
            let clean = lexically_clean(dir);
            if clean == Path::new("/") {
                return;
            }
            let s = clean.to_string_lossy().into_owned();
            if !prefixes.contains(&s) {
                prefixes.push(s);
            }
        };
        if let Some(h) = home {
            add(&mut prefixes, h);
            if let Some(first) = prefixes.first().cloned() {
                if let Ok(resolved) = fs::canonicalize(&first) {
                    add(&mut prefixes, &resolved);
                }
            }
        }
        Self { prefixes }
    }

    pub fn abbreviate(&self, path: &str) -> String {
        for home in &self.prefixes {
            if path == home {
                return "~".to_string();
            }
            if let Some(after) = path.strip_prefix(home.as_str()) {
                if after.starts_with('/') {
                    let rest = after.trim_start_matches('/');
                    if rest.is_empty() {
                        return "~".to_string();
                    }
                    return format!("~/{rest}");
                }
            }
        }
        path.to_owned()
    }
}

pub fn abbreviate_home(path: &Path, home: Option<&Path>) -> String {
    HomeAbbreviator::new(home).abbreviate(&path.to_string_lossy())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusReport {
    pub tasks: Vec<StatusTaskEntry>,
    pub merging: bool,
}

/// Result of collecting a `tasks status` report while accumulating scan,
/// claim-file, and lock errors alongside all valid active/blocked tasks and
/// merge state (matching Go `statusTask`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReportResult {
    pub report: StatusReport,
    pub errors: Vec<String>,
}

impl StatusReportResult {
    pub fn joined_error(&self) -> Option<String> {
        if self.errors.is_empty() {
            None
        } else {
            Some(self.errors.join("\n"))
        }
    }
}

/// JSON schema matching Go `taskActivity` in `internal/cli/status.go`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusTaskEntry {
    pub number: usize,
    pub title: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Cached directory listing of `claim-*.json` and `*.lock` files in the local
/// state directory so per-task checks skip absent files without ENOENT syscalls
/// and never create files or directories on read-only status calls.
pub struct ActivityState {
    directory: PathBuf,
    present: Option<HashSet<String>>,
}

impl ActivityState {
    pub fn read(directory: &Path) -> Self {
        let entries = match fs::read_dir(directory) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Self {
                    directory: directory.to_path_buf(),
                    present: Some(HashSet::new()),
                };
            }
            Err(_) => {
                return Self {
                    directory: directory.to_path_buf(),
                    present: None,
                };
            }
        };
        let mut present = HashSet::new();
        for entry in entries {
            let Ok(entry) = entry else {
                return Self {
                    directory: directory.to_path_buf(),
                    present: None,
                };
            };
            if let Some(name) = entry.file_name().to_str() {
                if (name.starts_with("claim-") && name.ends_with(".json"))
                    || name.ends_with(".lock")
                {
                    present.insert(name.to_owned());
                }
            }
        }
        Self {
            directory: directory.to_path_buf(),
            present: Some(present),
        }
    }

    fn has(&self, name: &str) -> bool {
        match self.present {
            Some(ref set) => set.contains(name),
            None => true,
        }
    }
}

/// Effective task status and saved session metadata derived strictly read-only
/// (never creates state directories or lock files), matching Go `describeActivity`.
#[derive(Debug, Clone)]
pub struct DescribedTaskActivity {
    pub status: String,
    pub pid: Option<u32>,
    pub worktree: Option<String>,
    pub session: Option<String>,
    pub reason: Option<String>,
    pub record: Option<TaskSessionRecord>,
    pub live: bool,
}

fn describe_task_activity_with_probe<FProbe>(
    state: &ActivityState,
    task: &Task,
    include_archived_session: bool,
    mut probe_lock: FProbe,
) -> Result<DescribedTaskActivity, String>
where
    FProbe: FnMut(&Path) -> Result<bool, String>,
{
    let mut status = task.status.clone();
    let mut pid = None;
    let mut worktree = None;
    let mut session = None;
    let mut reason = None;

    if task.archived && !include_archived_session {
        return Ok(DescribedTaskActivity {
            status,
            pid,
            worktree,
            session,
            reason,
            record: None,
            live: false,
        });
    }

    let claim_name = format!("claim-{}.json", task.number);
    let record = if state.has(&claim_name) {
        read_task_session(&state.directory, task.number)?
    } else {
        None
    };

    if let Some(ref rec) = record {
        if !rec.worktree.is_empty() {
            worktree = Some(rec.worktree.clone());
        }
        if !rec.session_file.is_empty() {
            session = Some(rec.session_file.clone());
        }
        if !rec.reason.is_empty() {
            reason = Some(rec.reason.clone());
        }
    }

    if task.archived {
        return Ok(DescribedTaskActivity {
            status,
            pid,
            worktree,
            session,
            reason,
            record,
            live: false,
        });
    }

    let prefix = task.prefix();
    let mut live = false;
    let lock_path = active_lock_path(&state.directory, &prefix, task.number, record.as_ref());
    let lock_name = lock_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if state.has(lock_name) {
        live = probe_lock(&lock_path)?;
    }

    if live {
        status = "active".to_string();
        if lock_path == run_lock_path(&state.directory, task.number) {
            pid = record.as_ref().and_then(|r| r.pid).filter(|&p| p > 0);
        }
    } else if status == "active" {
        let task_lock = task_lock_path(&state.directory, &prefix, task.number);
        let mut held = false;
        if lock_path != task_lock {
            let task_lock_name = task_lock.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if state.has(task_lock_name) {
                held = probe_lock(&task_lock)?;
            }
        }
        if !held {
            status = "blocked".to_string();
            reason = Some("previous run stopped; run this task again to continue".to_string());
        }
    }

    Ok(DescribedTaskActivity {
        status,
        pid,
        worktree,
        session,
        reason,
        record,
        live,
    })
}

pub fn describe_task_activity_in_state(
    state: &ActivityState,
    task: &Task,
    include_archived_session: bool,
) -> Result<DescribedTaskActivity, String> {
    describe_task_activity_with_probe(state, task, include_archived_session, |p| {
        probe_lock_held(p).map_err(|e| e.to_string())
    })
}

pub fn describe_task_activity(
    state_dir: &Path,
    task: &Task,
    include_archived_session: bool,
) -> Result<DescribedTaskActivity, String> {
    let state = ActivityState::read(state_dir);
    describe_task_activity_in_state(&state, task, include_archived_session)
}

const MAX_SESSION_HEADER_BYTES: u64 = 64 << 10;

fn open_validated_session(record: &TaskSessionRecord) -> Result<Option<fs::File>, String> {
    let session_path = Path::new(&record.session_file);
    let (file, _) = match open_regular_file(session_path, true) {
        Ok(v) => v,
        Err(SafeFsError::NotFound) => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", session_path.display())),
    };
    let mut reader = BufReader::new(file);
    let mut header_line = Vec::new();
    let n = reader
        .by_ref()
        .take(MAX_SESSION_HEADER_BYTES)
        .read_until(b'\n', &mut header_line)
        .map_err(|e| format!("read session header {}: {e}", session_path.display()))?;
    if n == 0 || header_line.last() != Some(&b'\n') {
        return Err(format!(
            "invalid Pi session header in {}",
            session_path.display()
        ));
    }
    validate_header(
        &header_line,
        Path::new(&record.worktree),
        record.session_id.as_deref(),
    )?;
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("seek session {}: {e}", session_path.display()))?;
    Ok(Some(reader.into_inner()))
}

pub fn build_status_report_with_errors(
    opened: &OpenedRepository,
    _env: &DiscoveryEnv,
    store: &TaskStore<'_>,
) -> StatusReportResult {
    let mut errors = Vec::new();
    let tasks = match store.scan_with_errors(false, false) {
        Ok(res) => {
            errors.extend(res.errors);
            res.tasks
        }
        Err(e) => {
            errors.push(e);
            Vec::new()
        }
    };
    let state_dir = repo_state_dir(&opened.common_dir);
    let activity = ActivityState::read(&state_dir);
    let merging = if activity.has("merge.lock") {
        match probe_lock_held(&state_dir.join("merge.lock")) {
            Ok(held) => held,
            Err(e) => {
                errors.push(e.to_string());
                false
            }
        }
    } else {
        false
    };

    let mut items = Vec::new();
    for t in tasks {
        let described = match describe_task_activity_with_probe(&activity, &t, false, |p| {
            probe_lock_held(p).map_err(|e| e.to_string())
        }) {
            Ok(d) => d,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        if !matches!(described.status.as_str(), "active" | "blocked") {
            continue;
        }
        items.push(StatusTaskEntry {
            number: t.number,
            title: t.title,
            status: described.status,
            pid: described.pid,
            worktree: described.worktree,
            session: described.session,
            reason: described.reason,
        });
    }
    StatusReportResult {
        report: StatusReport {
            tasks: items,
            merging,
        },
        errors,
    }
}

pub fn build_status_report(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
) -> Result<StatusReport, String> {
    let outcome = build_status_report_with_errors(opened, env, store);
    if let Some(err) = outcome.joined_error() {
        return Err(err);
    }
    Ok(outcome.report)
}

/// Render human-readable `tasks status` output matching Go `statusTask` in
/// `internal/cli/status.go`.
pub fn render_status_report(
    out: &mut dyn Write,
    report: &StatusReport,
    prefix: &str,
    p: Presentation,
    home: &HomeAbbreviator,
    has_errors: bool,
) -> std::io::Result<()> {
    if report.merging {
        writeln!(
            out,
            "{}",
            p.label("A local merge operation is in progress.", "🔄", "1;36")
        )?;
    }
    for task in &report.tasks {
        let mut status = p.status(&task.status);
        if let Some(pid) = task.pid.filter(|&pid| pid > 0) {
            status = format!("{status} (pid {pid})");
        }
        writeln!(
            out,
            "{}  {}  {}",
            p.paint(&format_id(prefix, task.number), "4"),
            status,
            p.paint(&task.title, "3"),
        )?;
        if let Some(ref wt) = task.worktree {
            if !wt.is_empty() {
                writeln!(out, "  Checkout: {}", p.inline(&home.abbreviate(wt)))?;
            }
        }
        if let Some(ref sess) = task.session {
            if !sess.is_empty() {
                writeln!(out, "  Session: {}", p.inline(&home.abbreviate(sess)))?;
            }
        }
        if let Some(ref reason) = task.reason {
            if !reason.is_empty() {
                writeln!(out, "  {}", p.text(reason))?;
            }
        }
    }
    if !has_errors && !report.merging && report.tasks.is_empty() {
        writeln!(out, "No active runs, merges or blocked tasks.")?;
    }
    Ok(())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReservationKind {
    CheckedOut,
    RebaseHead,
    RebaseUpdate,
    Bisect,
}

impl ReservationKind {
    fn err(self, path: &Path) -> String {
        match self {
            ReservationKind::CheckedOut => format!("still checked out at {}", path.display()),
            ReservationKind::RebaseHead => {
                format!("rebase at {} still uses the branch", path.display())
            }
            ReservationKind::RebaseUpdate => {
                format!("rebase at {} will update the branch", path.display())
            }
            ReservationKind::Bisect => {
                format!("bisect at {} still uses the branch", path.display())
            }
        }
    }
}

#[derive(Default)]
struct BranchReservations {
    by_branch: HashMap<String, String>,
    global: Option<String>,
}

impl BranchReservations {
    fn check(&self, name: &str) -> Result<(), String> {
        if let Some(err) = self.by_branch.get(name) {
            return Err(err.clone());
        }
        if let Some(ref err) = self.global {
            return Err(err.clone());
        }
        Ok(())
    }
}

fn collect_branch_reservations(entries: &[TaskCheckout]) -> BranchReservations {
    let mut res = BranchReservations::default();
    let global = inspect_branch_reservations(entries, &mut |branch, kind, path| {
        res.by_branch
            .entry(branch.to_owned())
            .or_insert_with(|| kind.err(path));
        false
    });
    res.global = global.err();
    res
}

fn check_branch_reservations(entries: &[TaskCheckout], name: &str) -> Result<(), String> {
    let mut matched: Option<String> = None;
    let err = inspect_branch_reservations(entries, &mut |branch, kind, path| {
        if branch == name {
            matched = Some(kind.err(path));
            return true;
        }
        false
    });
    if let Some(m) = matched {
        return Err(m);
    }
    err
}

const MAX_RESERVATION_BYTES: u64 = 1024 * 1024;

fn read_branch_reservation(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match read_bounded_regular_file(path, true, MAX_RESERVATION_BYTES) {
        Ok((data, _)) => Ok(Some(data)),
        Err(SafeFsError::NotFound) => Ok(None),
        Err(SafeFsError::NotRegularFile) => Err(format!(
            "cannot inspect branch reservation at {}",
            path.display()
        )),
        Err(e) => Err(format!(
            "read branch reservation at {}: {e}",
            path.display()
        )),
    }
}

fn inspect_rebase_updates(
    dir: &Path,
    reserve: &mut dyn FnMut(&str, ReservationKind, &Path) -> bool,
) -> Result<bool, String> {
    let path = dir.join("update-refs");
    let Some(data) = read_branch_reservation(&path)? else {
        return Ok(false);
    };
    if data.is_empty() {
        return Ok(false);
    }
    // Git writes triples of ref name, original OID and new OID, one per line.
    let text = String::from_utf8_lossy(&data);
    let trimmed = text.strip_suffix('\n').unwrap_or(&text);
    let lines: Vec<&str> = trimmed.split('\n').collect();
    if !lines.len().is_multiple_of(3) {
        return Err(format!(
            "cannot inspect rebase ref updates at {}",
            path.display()
        ));
    }
    for i in (0..lines.len()).step_by(3) {
        if reserve(lines[i], ReservationKind::RebaseUpdate, dir) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Walk `entries` in order, invoking `reserve` for each branch-specific
/// reservation (checked-out branch, active `rebase-merge`/`rebase-apply`
/// `head-name` and `update-refs`, and active `BISECT_START`). Returning `true`
/// from `reserve` stops the scan immediately. Any worktree-wide error (such as
/// an invalid worktree registration) returns `Err(...)`.
fn inspect_branch_reservations(
    entries: &[TaskCheckout],
    reserve: &mut dyn FnMut(&str, ReservationKind, &Path) -> bool,
) -> Result<(), String> {
    for entry in entries {
        if entry.invalid_reason.is_some() {
            return Err(format!(
                "cannot check branch use in invalid worktree {}; inspect `git worktree list`",
                entry.work_dir.display()
            ));
        }
        if let Some(ref branch) = entry.head.branch {
            if reserve(branch, ReservationKind::CheckedOut, &entry.work_dir) {
                return Ok(());
            }
        }
        // Rebase and bisect detach HEAD but can still use the original branch.
        for rebase in ["rebase-merge", "rebase-apply"] {
            let dir = entry.git_dir.join(rebase);
            let meta = match fs::symlink_metadata(&dir) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.to_string()),
            };
            if !meta.file_type().is_dir() {
                return Err(format!("cannot inspect rebase state at {}", dir.display()));
            }
            let head_path = dir.join("head-name");
            let data = read_branch_reservation(&head_path)?.ok_or_else(|| {
                format!(
                    "cannot determine the rebase branch at {}",
                    entry.work_dir.display()
                )
            })?;
            let head_raw = String::from_utf8_lossy(&data);
            let head = head_raw.trim();
            if !head.starts_with("refs/heads/") && head != "detached HEAD" {
                return Err(format!(
                    "cannot determine the rebase branch at {}",
                    entry.work_dir.display()
                ));
            }
            if head != "detached HEAD"
                && reserve(head, ReservationKind::RebaseHead, &entry.work_dir)
            {
                return Ok(());
            }
            if inspect_rebase_updates(&dir, reserve)? {
                return Ok(());
            }
        }
        let bisect_path = entry.git_dir.join("BISECT_START");
        let Some(data) = read_branch_reservation(&bisect_path)? else {
            continue;
        };
        let start_raw = String::from_utf8_lossy(&data);
        let start = start_raw.trim();
        if start.is_empty() || start.chars().any(|c| matches!(c, ' ' | '\t' | '\r' | '\n')) {
            return Err(format!(
                "cannot determine the bisect branch at {}",
                entry.work_dir.display()
            ));
        }
        if start.starts_with("refs/heads/") {
            if reserve(start, ReservationKind::Bisect, &entry.work_dir) {
                return Ok(());
            }
        } else {
            let full = format!("refs/heads/{start}");
            if reserve(start, ReservationKind::Bisect, &entry.work_dir)
                || reserve(&full, ReservationKind::Bisect, &entry.work_dir)
            {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Case-insensitive map from lowercased full branch ref (`refs/heads/<topic_lower>`)
/// to the lexicographically smallest task ID recording that destination.
#[derive(Default)]
struct TopicIndex {
    by_ref_lower: HashMap<String, String>,
}

impl TopicIndex {
    fn from_topics(topics: &HashMap<String, String>) -> Self {
        let mut by_ref_lower: HashMap<String, String> = HashMap::with_capacity(topics.len());
        for (topic, id) in topics {
            let key = format!("refs/heads/{}", topic.to_lowercase());
            match by_ref_lower.get(&key) {
                Some(existing) if existing.as_str() <= id.as_str() => {}
                _ => {
                    by_ref_lower.insert(key, id.clone());
                }
            }
        }
        Self { by_ref_lower }
    }

    fn check(&self, ref_name: &str) -> Result<(), String> {
        if let Some(id) = self.by_ref_lower.get(&ref_name.to_lowercase()) {
            return Err(recorded_destination_error(id));
        }
        Ok(())
    }
}

fn recorded_destination_error(id: &str) -> String {
    format!("branch is the recorded destination for {id}; retarget that task first")
}

fn check_unrecorded_destination(
    topics: &HashMap<String, String>,
    ref_name: &str,
) -> Result<(), String> {
    if topics.is_empty() {
        return Ok(());
    }
    let lower = ref_name.to_lowercase();
    let Some(rest) = lower.strip_prefix("refs/heads/") else {
        return Ok(());
    };
    let mut matched: Option<&str> = None;
    for (topic, id) in topics {
        if topic.to_lowercase() == rest && matched.is_none_or(|m| id.as_str() < m) {
            matched = Some(id.as_str());
        }
    }
    if let Some(id) = matched {
        return Err(recorded_destination_error(id));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CleanupTarget {
    destination: String,
    default_target: String,
    metadata: gix::ObjectId,
}

fn cleanup_destination_with_store(
    store: &TaskStore<'_>,
    number: usize,
) -> Result<CleanupTarget, String> {
    let head_id = store.current_head_id()?;
    let default_target = store.config.default_target_branch.clone();
    validate_destination_name(&default_target)?;
    let mut target = CleanupTarget {
        destination: default_target.clone(),
        default_target: default_target.clone(),
        metadata: head_id,
    };

    if let Some(task) = store.read_optional(number)? {
        let rel = store.relative_path(&task);
        store.require_clean(&[&rel])?;
        target.destination = resolve_task_destination(&task, &default_target)?;
    }

    // Pin the revision even when no record exists: a commit can add one.
    let current = store.current_head_id()?;
    if current != head_id {
        return Err("task metadata changed during destination selection; retry".to_string());
    }
    Ok(target)
}

fn list_checkouts_for_cleanup(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
) -> Result<Vec<TaskCheckout>, String> {
    let trees = list_worktrees(opened)?;
    let mut primary: Option<TaskCheckout> = None;

    if opened.git_dir == opened.common_dir {
        if !opened.repo.is_bare() {
            if let Some(ref wd) = opened.work_dir {
                let head = read_head(opened)?;
                primary = Some(TaskCheckout {
                    name: None,
                    work_dir: lexically_clean(wd),
                    git_dir: opened.git_dir.clone(),
                    common_dir: opened.common_dir.clone(),
                    head,
                    locked: false,
                    invalid_reason: None,
                });
            }
        }
    } else if let Some(primary_wd) = primary_worktree_path(opened) {
        let primary_open = open_fail_closed(&primary_wd, env, &OpenHooks::default())?;
        if !primary_open.repo.is_bare()
            && primary_open.common_dir == opened.common_dir
            && primary_open.git_dir == opened.common_dir
        {
            if let Some(ref wd) = primary_open.work_dir {
                let head = read_head(&primary_open)?;
                primary = Some(TaskCheckout {
                    name: None,
                    work_dir: lexically_clean(wd),
                    git_dir: primary_open.git_dir,
                    common_dir: primary_open.common_dir,
                    head,
                    locked: false,
                    invalid_reason: None,
                });
            }
        }
    }

    let mut linked = Vec::with_capacity(trees.len());
    for wt in trees {
        let clean_wt_path = lexically_clean(&wt.path);
        if let Some(reason) = wt.invalid_reason {
            linked.push(TaskCheckout {
                name: Some(wt.name),
                work_dir: clean_wt_path,
                git_dir: PathBuf::new(),
                common_dir: opened.common_dir.clone(),
                head: HeadInfo {
                    branch: None,
                    id: None,
                    unborn: false,
                },
                locked: wt.locked,
                invalid_reason: Some(reason),
            });
            continue;
        }
        let expected_git_dir =
            match resolve_canonical_path(&opened.common_dir.join("worktrees").join(&wt.name)) {
                Ok(p) => p,
                Err(e) => {
                    linked.push(TaskCheckout {
                        name: Some(wt.name),
                        work_dir: clean_wt_path,
                        git_dir: PathBuf::new(),
                        common_dir: opened.common_dir.clone(),
                        head: HeadInfo {
                            branch: None,
                            id: None,
                            unborn: false,
                        },
                        locked: wt.locked,
                        invalid_reason: Some(e),
                    });
                    continue;
                }
            };
        let wt_open = match open_fail_closed(&wt.path, env, &OpenHooks::default()) {
            Ok(o) => o,
            Err(e) => {
                linked.push(TaskCheckout {
                    name: Some(wt.name),
                    work_dir: clean_wt_path,
                    git_dir: PathBuf::new(),
                    common_dir: opened.common_dir.clone(),
                    head: HeadInfo {
                        branch: None,
                        id: None,
                        unborn: false,
                    },
                    locked: wt.locked,
                    invalid_reason: Some(e),
                });
                continue;
            }
        };
        if wt_open.common_dir != opened.common_dir || wt_open.git_dir != expected_git_dir {
            linked.push(TaskCheckout {
                name: Some(wt.name),
                work_dir: clean_wt_path,
                git_dir: PathBuf::new(),
                common_dir: opened.common_dir.clone(),
                head: HeadInfo {
                    branch: None,
                    id: None,
                    unborn: false,
                },
                locked: wt.locked,
                invalid_reason: Some(format!(
                    "worktree {} has invalid .git link (expected gitdir {})",
                    wt.path.display(),
                    expected_git_dir.display()
                )),
            });
            continue;
        }
        let head = read_head(&wt_open)?;
        let work_dir = lexically_clean(&wt_open.work_dir.unwrap_or(wt.path));
        linked.push(TaskCheckout {
            name: Some(wt.name),
            work_dir,
            git_dir: wt_open.git_dir,
            common_dir: wt_open.common_dir,
            head,
            locked: wt.locked,
            invalid_reason: None,
        });
    }

    // Sort linked worktrees by cleaned worktree path (matching Go `command_cleanup.go`).
    linked.sort_by(|a, b| a.work_dir.cmp(&b.work_dir));

    let mut result = Vec::with_capacity(linked.len() + usize::from(primary.is_some()));
    if let Some(p) = primary {
        result.push(p);
    }
    result.extend(linked);
    Ok(result)
}

fn destination_checkout_from_entries<'a>(
    entries: &'a [TaskCheckout],
    dest: &str,
) -> Result<Option<&'a TaskCheckout>, String> {
    let dest_ref = format!("refs/heads/{dest}");
    let mut found: Option<&TaskCheckout> = None;
    for entry in entries {
        if entry.invalid_reason.is_some() {
            return Err(format!(
                "cannot locate {dest} with invalid checkout {}; inspect `git worktree list`",
                entry.work_dir.display()
            ));
        }
        if entry.head.branch.as_deref() == Some(dest_ref.as_str()) {
            if found.is_some() {
                return Err(format!(
                    "{dest} is checked out in multiple worktrees; resolve this before merging"
                ));
            }
            found = Some(entry);
        }
    }
    Ok(found)
}

fn resolve_destination_tip_uncached(
    opened: &OpenedRepository,
    default_target: &str,
    dest: &str,
) -> Result<gix::ObjectId, String> {
    let dest_ref = format!("refs/heads/{dest}");
    match reference_exact(opened, &dest_ref) {
        Ok(target) => {
            if target.symbolic.is_some() {
                return Err(format!("local {dest} is a symbolic ref"));
            }
            target
                .id
                .ok_or_else(|| format!("local {dest} has no direct target"))
        }
        Err(e) => {
            if e.contains("casing mismatch") {
                return Err(format!(
                    "local branch {dest:?} changed or does not match the exact branch name"
                ));
            }
            if dest != default_target {
                return Err(format!(
                    "recorded topic {dest:?} is missing; restore it before continuing: {e}"
                ));
            }
            Err(format!("read local {dest}: {e}"))
        }
    }
}

fn check_cleanup_integrated(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    source: gix::ObjectId,
    dest_tip: gix::ObjectId,
    dest: &str,
    entries: &[TaskCheckout],
) -> Result<bool, String> {
    if dest_tip == source {
        return Ok(true);
    }
    let dest_ref = format!("refs/heads/{dest}");
    if let Ok(Some(mb)) = opened.repo.merge_base(dest_tip, source) {
        if mb.detach() == source {
            return Ok(true);
        }
    }
    if opened
        .repo
        .is_shallow()
        .map_err(|e| format!("check shallow history: {e}"))?
    {
        return Err("cannot simulate cleanup merge with shallow history".to_string());
    }
    if let Some(entry) = destination_checkout_from_entries(entries, dest)? {
        let dest_open = open_fail_closed(&entry.work_dir, env, &OpenHooks::default())?;
        let cur_head = read_head(&dest_open)?;
        if cur_head.branch.as_deref() != Some(dest_ref.as_str()) || cur_head.id != Some(dest_tip) {
            return Err(format!("local {dest} changed during cleanup"));
        }
        return merge_would_keep_tree(&dest_open, env, source, dest_tip, &dest_ref, true);
    }
    merge_would_keep_tree(opened, env, source, dest_tip, &dest_ref, false)
}

struct CleanupPass<'a> {
    opened: &'a OpenedRepository,
    env: &'a DiscoveryEnv,
    apply: bool,
    preview_entries: Vec<TaskCheckout>,
    preview_store: Option<Result<TaskStore<'a>, String>>,
    targets: HashMap<usize, Result<CleanupTarget, String>>,
    tips: HashMap<(String, String), Result<gix::ObjectId, String>>,
    integrated: HashMap<(gix::ObjectId, gix::ObjectId, String), bool>,
    preview_topics: Option<Result<TopicIndex, String>>,
    committed_topics: HashMap<gix::ObjectId, TopicIndex>,
    preview_reservations: Option<BranchReservations>,
}

impl<'a> CleanupPass<'a> {
    fn new(
        opened: &'a OpenedRepository,
        env: &'a DiscoveryEnv,
        apply: bool,
        entries: Vec<TaskCheckout>,
    ) -> Self {
        Self {
            opened,
            env,
            apply,
            preview_entries: entries,
            preview_store: None,
            targets: HashMap::new(),
            tips: HashMap::new(),
            integrated: HashMap::new(),
            preview_topics: None,
            committed_topics: HashMap::new(),
            preview_reservations: None,
        }
    }

    fn preview_store(&mut self) -> Result<&TaskStore<'a>, String> {
        if self.preview_store.is_none() {
            self.preview_store = Some(TaskStore::open(self.opened, self.env));
        }
        match self.preview_store.as_ref().unwrap() {
            Ok(s) => Ok(s),
            Err(e) => Err(e.clone()),
        }
    }

    fn select_destination(&mut self, number: usize) -> Result<CleanupTarget, String> {
        if self.apply {
            let store = TaskStore::open(self.opened, self.env)?;
            return cleanup_destination_with_store(&store, number);
        }
        if let Some(cached) = self.targets.get(&number) {
            return cached.clone();
        }
        let res = match self.preview_store() {
            Ok(store) => cleanup_destination_with_store(store, number),
            Err(e) => Err(e),
        };
        self.targets.insert(number, res.clone());
        res
    }

    fn destination_tip(
        &mut self,
        default_target: &str,
        dest: &str,
    ) -> Result<gix::ObjectId, String> {
        if self.apply {
            return resolve_destination_tip_uncached(self.opened, default_target, dest);
        }
        let key = (dest.to_owned(), default_target.to_owned());
        if let Some(cached) = self.tips.get(&key) {
            return cached.clone();
        }
        let res = resolve_destination_tip_uncached(self.opened, default_target, dest);
        self.tips.insert(key, res.clone());
        res
    }

    fn cleanup_integrated(
        &mut self,
        source: gix::ObjectId,
        dest_tip: gix::ObjectId,
        dest: &str,
    ) -> Result<bool, String> {
        if !self.apply {
            let key = (source, dest_tip, dest.to_owned());
            if let Some(&cached) = self.integrated.get(&key) {
                return Ok(cached);
            }
            let ok = check_cleanup_integrated(
                self.opened,
                self.env,
                source,
                dest_tip,
                dest,
                &self.preview_entries,
            )?;
            self.integrated.insert(key, ok);
            return Ok(ok);
        }
        let fresh = list_checkouts_for_cleanup(self.opened, self.env)?;
        check_cleanup_integrated(self.opened, self.env, source, dest_tip, dest, &fresh)
    }

    fn require_unrecorded_destination_preview(&mut self, ref_name: &str) -> Result<(), String> {
        if self.preview_topics.is_none() {
            let res = match self.preview_store() {
                Ok(store) => store
                    .recorded_topics()
                    .map(|topics| TopicIndex::from_topics(&topics))
                    .map_err(|e| format!("cannot verify task destinations: {e}")),
                Err(e) => Err(format!("cannot verify task destinations: {e}")),
            };
            self.preview_topics = Some(res);
        }
        match self.preview_topics.as_ref().unwrap() {
            Ok(idx) => idx.check(ref_name),
            Err(e) => Err(e.clone()),
        }
    }

    fn require_unrecorded_destination_apply(
        &mut self,
        expected_metadata: gix::ObjectId,
        ref_name: &str,
    ) -> Result<(), String> {
        let store = TaskStore::open(self.opened, self.env)
            .map_err(|e| format!("cannot verify task destinations: {e}"))?;
        let head_id = store
            .current_head_id()
            .map_err(|e| format!("cannot verify task destinations: {e}"))?;
        if head_id != expected_metadata {
            return Err(
                "cannot verify task destinations: task metadata changed during cleanup; retry"
                    .to_string(),
            );
        }
        if let std::collections::hash_map::Entry::Vacant(e) = self.committed_topics.entry(head_id) {
            let raw = store
                .committed_topics_at(head_id)
                .map_err(|e| format!("cannot verify task destinations: {e}"))?;
            e.insert(TopicIndex::from_topics(&raw));
        }
        let working = store
            .working_topics()
            .map_err(|e| format!("cannot verify task destinations: {e}"))?;
        self.committed_topics[&head_id].check(ref_name)?;
        check_unrecorded_destination(&working, ref_name)
    }

    fn check_preview_branch_reservations(
        &mut self,
        retained: &[TaskCheckout],
        ref_name: &str,
    ) -> Result<(), String> {
        if self.preview_reservations.is_none() {
            self.preview_reservations = Some(collect_branch_reservations(retained));
        }
        self.preview_reservations.as_ref().unwrap().check(ref_name)
    }
}

#[allow(clippy::too_many_arguments)]
fn clean_merged_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    state_dir: &Path,
    entry: &TaskCheckout,
    cwd: &Path,
    prefix: &str,
    number: usize,
    selected: &CleanupTarget,
    apply: bool,
    pass: &mut CleanupPass<'_>,
) -> Result<(), String> {
    let Some(ref wt_name) = entry.name else {
        return Err("not an unlocked linked task checkout".to_string());
    };
    if entry.locked || entry.invalid_reason.is_some() {
        return Err("not an unlocked linked task checkout".to_string());
    }
    let Some(ref branch) = entry.head.branch else {
        return Err("not an unlocked linked task checkout".to_string());
    };
    let Some(head_id) = entry.head.id else {
        return Err("task checkout has no commit".to_string());
    };

    let target = resolve_canonical_path(&entry.work_dir)?;
    let caller = resolve_canonical_path(cwd)?;
    let exp_clean = lexically_clean(&entry.work_dir);
    let caller_clean = lexically_clean(cwd);
    if caller.starts_with(&target) || caller_clean.starts_with(&exp_clean) {
        return Err(
            "current directory is inside this checkout; run `tasks cleanup` elsewhere".to_string(),
        );
    }

    let base = pass.destination_tip(&selected.default_target, &selected.destination)?;
    let integrated = pass.cleanup_integrated(head_id, base, &selected.destination)?;
    if !integrated {
        return Err(format!(
            "branch is not merged into local {}",
            selected.destination
        ));
    }

    let wt_open = open_fail_closed(&entry.work_dir, env, &OpenHooks::default())?;
    let cur_head = read_head(&wt_open)?;
    if cur_head != entry.head {
        return Err("task checkout has changed".to_string());
    }

    let audit = require_clean_worktree(&wt_open)?;
    if audit.has_skip_worktree {
        return Err("index has skip-worktree entries".to_string());
    }
    if audit.has_gitlink {
        return Err("checkout contains a submodule".to_string());
    }

    for tree in list_worktrees(opened)? {
        if tree.name == *wt_name {
            continue;
        }
        let tree_clean = lexically_clean(&tree.path);
        let tree_canon = fs::canonicalize(&tree.path).unwrap_or_else(|_| tree_clean.clone());
        if tree_canon.starts_with(&target) || tree_clean.starts_with(&exp_clean) {
            return Err("checkout contains another registered worktree".to_string());
        }
    }
    if let Some(primary_wd) = primary_worktree_path(opened) {
        let primary_clean = lexically_clean(&primary_wd);
        let primary_canon = fs::canonicalize(&primary_wd).unwrap_or_else(|_| primary_clean.clone());
        if primary_canon != target
            && (primary_canon.starts_with(&target) || primary_clean.starts_with(&exp_clean))
        {
            return Err("checkout contains another registered worktree".to_string());
        }
    }
    check_no_nested_git_repos(&target)?;

    let id = format_id(prefix, number);
    let lease_path = checkout_use_lock_path(state_dir, &id);
    if !apply {
        pass.require_unrecorded_destination_preview(branch)?;
        let held = probe_any_lock_held(&lease_path).map_err(|e| e.to_string())?;
        if held {
            return Err("checkout is in use by tasks sh or cleanup".to_string());
        }
        return Ok(());
    }

    // Serialize removal with tasks merges and keep out new shell commands
    // until remove_worktree_with_cwd has rechecked and pruned the registration.
    let _lease = StateLock::try_exclusive(&lease_path).map_err(|e| match e {
        LockError::Busy => "checkout is in use by tasks sh or cleanup".to_string(),
        LockError::Io(m) => m,
    })?;
    let _merge_lock =
        StateLock::try_exclusive(&state_dir.join("merge.lock")).map_err(|e| e.to_string())?;
    let dest_ref = format!("refs/heads/{}", selected.destination);
    let mut expected = BTreeMap::new();
    expected.insert(branch.clone(), Some(head_id));
    expected.insert(dest_ref, Some(base));
    expected.insert(STORE_BRANCH.to_string(), Some(selected.metadata));
    let _refs = RefTransaction::lock_refs(opened, &expected).map_err(|e| e.to_string())?;
    pass.require_unrecorded_destination_apply(selected.metadata, branch)?;

    let exp_paths = ExpectedWorktreePaths {
        git_dir: wt_open.git_dir.clone(),
        common_dir: wt_open.common_dir.clone(),
        work_dir: entry.work_dir.clone(),
    };
    remove_worktree_with_cwd(
        opened,
        env,
        wt_name,
        &exp_paths,
        &entry.head,
        true,
        Some(cwd),
    )
}

#[allow(clippy::too_many_arguments)]
fn clean_merged_branch(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    target: &crate::inspect::RefTarget,
    retained: &[TaskCheckout],
    selected: &CleanupTarget,
    apply: bool,
    pass: &mut CleanupPass<'_>,
) -> Result<(), String> {
    if target.symbolic.is_some() {
        return Err("symbolic branch refs are protected".to_string());
    }
    let Some(ref_id) = target.id else {
        return Err("symbolic branch refs are protected".to_string());
    };
    let tip = pass.destination_tip(&selected.default_target, &selected.destination)?;
    let integrated = pass.cleanup_integrated(ref_id, tip, &selected.destination)?;
    if !integrated {
        return Err(format!(
            "branch is not merged into local {}",
            selected.destination
        ));
    }
    if !apply {
        pass.require_unrecorded_destination_preview(name)?;
        return pass.check_preview_branch_reservations(retained, name);
    }

    // Keep the merge check and the metadata that selected its destination
    // valid through deletion (ADR-0009).
    let dest_ref = format!("refs/heads/{}", selected.destination);
    let mut expected = BTreeMap::new();
    expected.insert(name.to_owned(), Some(ref_id));
    expected.insert(dest_ref, Some(tip));
    expected.insert(STORE_BRANCH.to_string(), Some(selected.metadata));
    let tx = RefTransaction::prepare(opened, Some(name), None, &expected, None, "")
        .map_err(|e| e.to_string())?;
    pass.require_unrecorded_destination_apply(selected.metadata, name)?;
    let fresh = list_checkouts_for_cleanup(opened, env)?;
    check_branch_reservations(&fresh, name)?;
    tx.commit().map_err(|e| e.to_string())
}

/// Preview or apply cleanup of merged task worktrees (Pass 1, sorted by cleaned
/// worktree path) and branches (Pass 2, sorted by ref name), matching Go
/// `internal/cli/command_cleanup.go`. Returns the number of preview removals
/// (`0` in `--apply` mode).
#[allow(clippy::too_many_arguments)]
pub fn run_cleanup(
    cwd: &Path,
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    prefix: &str,
    filter_number: Option<usize>,
    apply: bool,
    _sig_env: &SignatureEnv,
    out: &mut dyn Write,
    out_pres: Presentation,
) -> Result<usize, String> {
    let state_dir = repo_state_dir(&opened.common_dir);
    if apply {
        ensure_state_dir(&state_dir)?;
    } else {
        validate_existing_state_dir(&state_dir)?;
    }

    let entries = list_checkouts_for_cleanup(opened, env)?;
    let branch_prefix = format!("refs/heads/task/{}-", prefix.to_ascii_lowercase());
    let refs = references_with_prefix(opened, &branch_prefix)?;
    let matches = |n: usize| n != 0 && filter_number.is_none_or(|want| want == n);
    let branches: Vec<(String, crate::inspect::RefTarget)> = refs
        .into_iter()
        .filter(|(name, _)| task_branch_number(prefix, name).is_some_and(matches))
        .collect();

    let mut pass = CleanupPass::new(opened, env, apply, entries.clone());
    let mut preview_removals = 0usize;

    let mut attempt = |n: usize,
                       label: &str,
                       pass: &mut CleanupPass<'_>,
                       clean: &mut dyn FnMut(&mut CleanupPass<'_>) -> Result<(), String>|
     -> bool {
        let res = (|| -> Result<(), String> {
            let _task_lock = if apply {
                Some(acquire_task_lock(&state_dir, prefix, n)?)
            } else {
                let lock_path = task_lock_path(&state_dir, prefix, n);
                let held = probe_lock_held(&lock_path).map_err(|e| e.to_string())?;
                if held {
                    return Err("task is running".to_string());
                }
                None
            };
            clean(pass)
        })();
        let display = out_pres.inline(label);
        match res {
            Err(reason) => {
                let _ = writeln!(out, "Keep {display}: {}", out_pres.text(&reason));
                false
            }
            Ok(()) if apply => {
                let _ = writeln!(out, "Removed {display}");
                true
            }
            Ok(()) => {
                let _ = writeln!(out, "Would remove {display}");
                preview_removals += 1;
                true
            }
        }
    };

    // Pass 1: worktrees sorted by cleaned worktree path.
    // In preview, simulate removal only for checkouts that passed all checks.
    // Apply inspects fresh registrations under lock before deleting a ref.
    let mut retained: Vec<TaskCheckout> = Vec::with_capacity(entries.len());
    for entry in &entries {
        let n = entry
            .head
            .branch
            .as_deref()
            .and_then(|b| task_branch_number(prefix, b))
            .unwrap_or(0);
        if !matches(n) || entry.name.is_none() {
            retained.push(entry.clone());
            continue;
        }
        let label = entry.work_dir.display().to_string();
        let removed = attempt(n, &label, &mut pass, &mut |pass| {
            let target = pass.select_destination(n)?;
            clean_merged_worktree(
                opened, env, &state_dir, entry, cwd, prefix, n, &target, apply, pass,
            )
        });
        if !removed {
            retained.push(entry.clone());
        }
    }

    // Pass 2: branches sorted by full ref name (`BTreeMap` iteration order).
    for (name, target_ref) in &branches {
        let Some(n) = task_branch_number(prefix, name) else {
            continue;
        };
        let short = name.strip_prefix("refs/heads/").unwrap_or(name);
        let label = format!("branch {short}");
        attempt(n, &label, &mut pass, &mut |pass| {
            let selected = pass.select_destination(n)?;
            clean_merged_branch(
                opened, env, name, target_ref, &retained, &selected, apply, pass,
            )
        });
    }

    Ok(preview_removals)
}

pub fn find_cleanup_candidates(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
    filter_number: Option<usize>,
) -> Result<Vec<CleanupCandidate>, String> {
    let entries = list_checkouts_for_cleanup(opened, env)?;
    let recorded = store.recorded_topics()?;
    let topic_index = TopicIndex::from_topics(&recorded);
    let branch_prefix = format!(
        "refs/heads/task/{}-",
        store.config.prefix.to_ascii_lowercase()
    );
    let refs = references_with_prefix(opened, &branch_prefix)?;
    let mut out = Vec::new();

    for (ref_name, target) in refs {
        if target.symbolic.is_some() {
            continue;
        }
        let Some(tip) = target.id else { continue };
        let Some(num) = task_branch_number(&store.config.prefix, &ref_name) else {
            continue;
        };
        if let Some(want) = filter_number {
            if num != want {
                continue;
            }
        }
        // ADR-0009: Never delete a task branch recorded as another task's `Topic:` destination!
        if topic_index.check(&ref_name).is_err() {
            continue;
        }
        let Ok(selected) = cleanup_destination_with_store(store, num) else {
            continue;
        };
        let Ok(dest_tip) = resolve_destination_tip_uncached(
            opened,
            &selected.default_target,
            &selected.destination,
        ) else {
            continue;
        };
        let dest_ref = format!("refs/heads/{}", selected.destination);
        let Ok(true) =
            check_cleanup_integrated(opened, env, tip, dest_tip, &selected.destination, &entries)
        else {
            continue;
        };
        let wt = entries
            .iter()
            .find(|e| {
                e.name.is_some()
                    && e.invalid_reason.is_none()
                    && e.head.branch.as_deref() == Some(ref_name.as_str())
            })
            .and_then(|e| e.name.clone().map(|name| (name, e.work_dir.clone())));
        out.push(CleanupCandidate {
            id: format_id(&store.config.prefix, num),
            number: num,
            branch: ref_name,
            tip,
            worktree: wt,
            topic: selected.destination,
            dest_ref,
            dest_tip,
        });
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub fn apply_cleanup(
    cwd: &Path,
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    prefix: &str,
    filter_number: Option<usize>,
    sig_env: &SignatureEnv,
    out: &mut dyn Write,
    out_pres: Presentation,
) -> Result<(), String> {
    run_cleanup(
        cwd,
        opened,
        env,
        prefix,
        filter_number,
        true,
        sig_env,
        out,
        out_pres,
    )?;
    Ok(())
}

/// Suppress unused warnings for ActorSignature if not referenced directly.
#[allow(dead_code)]
fn _keep_sig(_: &ActorSignature) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::TempDir;

    #[test]
    fn task_branch_number_and_id_matching_cover_exact_and_suffixed_branches() {
        assert_eq!(
            task_branch_number("TASKS", "refs/heads/task/tasks-318"),
            Some(318)
        );
        assert_eq!(
            task_branch_number("TASKS", "refs/heads/task/tasks-318-2051813783"),
            Some(318)
        );
        assert_eq!(
            task_branch_number("TASKS", "refs/heads/task/tasks-318-alt-2"),
            Some(318)
        );
        assert_eq!(
            task_branch_number("TASKS", "refs/heads/task/tasks-0318"),
            None
        );
        assert_eq!(
            task_branch_number("TASKS", "refs/heads/task/tasks-318a"),
            None
        );
        assert_eq!(
            task_branch_number("TASKS", "refs/heads/task/tasks-318/sub"),
            None
        );
        assert_eq!(
            task_branch_number("TASKS", "refs/heads/task/other-318"),
            None
        );
        assert_eq!(task_branch_number("TASKS", "refs/heads/main"), None);

        assert!(is_task_branch_for_id(
            "refs/heads/task/tasks-318",
            "TASKS-318"
        ));
        assert!(is_task_branch_for_id(
            "refs/heads/task/tasks-318-2051813783",
            "TASKS-318"
        ));
        assert!(!is_task_branch_for_id(
            "refs/heads/task/tasks-3180",
            "TASKS-318"
        ));
        assert!(!is_task_branch_for_id(
            "refs/heads/task/tasks-318/sub",
            "TASKS-318"
        ));
        assert!(!is_task_branch_for_id(
            "refs/heads/task/other-318",
            "TASKS-318"
        ));
    }

    #[test]
    fn ensure_worktree_parent_creates_real_dir_and_refuses_symlinks_and_files() {
        let tmp = TempDir::new().unwrap();

        // 1. Creates missing directory with mode 0o755 (masked by process umask).
        let fresh = tmp.path().join(".agent-worktrees");
        let created = ensure_worktree_parent(&fresh).unwrap();
        assert_eq!(created, fresh);
        let meta = fs::symlink_metadata(&fresh).unwrap();
        assert!(meta.file_type().is_dir());
        assert!(!meta.file_type().is_symlink());
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode & 0o700, 0o700, "owner rwx expected, got {mode:o}");
        assert_eq!(mode & !0o755, 0, "mode must not exceed 0o755, got {mode:o}");

        // 2. Idempotent when real directory already exists.
        assert_eq!(ensure_worktree_parent(&fresh).unwrap(), fresh);

        // 3. Refuses symlink to existing directory (even with trailing slash).
        let target = tmp.path().join("real-target");
        fs::create_dir(&target).unwrap();
        let sym_dir = tmp.path().join("sym-dir");
        symlink(&target, &sym_dir).unwrap();
        let err = ensure_worktree_parent(&sym_dir).unwrap_err();
        assert!(err.contains("must not be a symlink"), "got: {err}");
        let err_slash = ensure_worktree_parent(&sym_dir.join("")).unwrap_err();
        assert!(
            err_slash.contains("must not be a symlink"),
            "trailing-slash symlink must also be refused, got: {err_slash}"
        );

        // 4. Refuses dangling symlink.
        let dangling = tmp.path().join("dangling");
        symlink(tmp.path().join("nonexistent"), &dangling).unwrap();
        let err = ensure_worktree_parent(&dangling).unwrap_err();
        assert!(err.contains("must not be a symlink"), "got: {err}");

        // 5. Refuses regular file.
        let regular = tmp.path().join("regular-file");
        fs::write(&regular, b"not a dir").unwrap();
        let err = ensure_worktree_parent(&regular).unwrap_err();
        assert!(err.contains("must be a directory"), "got: {err}");
    }

    #[test]
    fn task_lock_path_uses_prefix_and_guards_run_collision() {
        let dir = Path::new("/repo/.git/tasks");
        assert_eq!(task_lock_path(dir, "TASKS", 42), dir.join("tasks-42.lock"));
        assert_eq!(
            task_lock_path(dir, "EXAMPLE", 1),
            dir.join("example-1.lock")
        );
        assert_eq!(task_lock_path(dir, "RUN", 1), dir.join("task-run-1.lock"));
        assert_eq!(task_lock_path(dir, "run", 9), dir.join("task-run-9.lock"));
        assert_ne!(task_lock_path(dir, "RUN", 1), run_lock_path(dir, 1));
    }

    #[test]
    fn task_lock_busy_error_formats_with_and_without_saved_checkout() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("tasks");
        fs::create_dir(&state_dir).unwrap();

        assert_eq!(
            task_lock_busy_error(&state_dir, "EXAMPLE", 7),
            "EXAMPLE-7 already has a running agent or task operation"
        );

        let wt = "/tmp/example-7-worktree";
        write_task_session(
            &state_dir,
            7,
            &TaskSessionRecord {
                worktree: wt.to_string(),
                branch: "refs/heads/task/example-7".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            task_lock_busy_error(&state_dir, "EXAMPLE", 7),
            format!("EXAMPLE-7 already has a running agent or task operation: {wt}")
        );
    }

    #[test]
    fn managed_worker_terminate_forwards_signal_and_escalates_to_sigkill_on_pgroup() {
        let tmp = TempDir::new().unwrap();

        // 1. Graceful exit on SIGTERM without waiting for the full grace period.
        let ready1 = tmp.path().join("ready1");
        let got_term = tmp.path().join("got-term");
        let mut cmd1 = Command::new("/bin/sh");
        cmd1.args([
            "-c",
            &format!(
                "trap 'echo term > {:?}; exit 0' TERM; echo ready > {:?}; while :; do sleep 0.05; done",
                got_term, ready1
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        // SAFETY: Runs in the forked child before `execve` and only calls
        // async-signal-safe `setsid()`.
        unsafe {
            cmd1.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child1 = cmd1.spawn().unwrap();
        let w1 = Arc::new(ManagedWorker::new(
            child1.id(),
            tmp.path().join("run-1.log"),
        ));
        let h1 = spawn_worker_monitor(child1, Arc::clone(&w1), None, None);
        let wait_ready = Instant::now();
        while !ready1.exists() {
            assert!(
                wait_ready.elapsed() < Duration::from_secs(5),
                "worker 1 never signaled ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let start = Instant::now();
        w1.terminate(libc::SIGTERM, Duration::from_secs(5));
        let elapsed = start.elapsed();
        h1.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(3),
            "graceful worker took too long to terminate: {elapsed:?}"
        );
        assert!(
            got_term.exists(),
            "worker 1 should have received forwarded SIGTERM"
        );

        // 2. Worker trapping/ignoring SIGTERM with a child in its process group:
        // must escalate to SIGKILL after grace period and kill the whole process group.
        let ready2 = tmp.path().join("ready2");
        let child_pid_file = tmp.path().join("child.pid");
        let mut cmd2 = Command::new("/bin/sh");
        cmd2.args([
            "-c",
            &format!(
                "trap '' TERM; sleep 60 & echo $! > {:?}; echo ready > {:?}; wait",
                child_pid_file, ready2
            ),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        // SAFETY: Runs in the forked child before `execve` and only calls
        // async-signal-safe `setsid()`.
        unsafe {
            cmd2.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child2 = cmd2.spawn().unwrap();
        let w2 = Arc::new(ManagedWorker::new(
            child2.id(),
            tmp.path().join("run-2.log"),
        ));
        let h2 = spawn_worker_monitor(child2, Arc::clone(&w2), None, None);
        let wait_ready2 = Instant::now();
        while !ready2.exists() {
            assert!(
                wait_ready2.elapsed() < Duration::from_secs(5),
                "worker 2 never signaled ready"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let grandchild_pid: libc::pid_t = fs::read_to_string(&child_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let grace = Duration::from_millis(200);
        let start2 = Instant::now();
        w2.terminate(libc::SIGTERM, grace);
        let elapsed2 = start2.elapsed();
        h2.join().unwrap();
        assert!(
            elapsed2 >= Duration::from_millis(150) && elapsed2 < Duration::from_secs(3),
            "expected escalation around grace period ({grace:?}), took {elapsed2:?}"
        );
        assert_eq!(
            w2.take_result().unwrap_err().0,
            128 + libc::SIGKILL,
            "worker ignoring SIGTERM should be killed with SIGKILL"
        );
        // Verify grandchild in the worker process group is also dead.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: Signal `0` performs an existence check on
            // `grandchild_pid` without delivering a signal.
            let alive = unsafe { libc::kill(grandchild_pid, 0) == 0 };
            if !alive {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "grandchild pid {grandchild_pid} survived process-group SIGKILL"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn sha256_and_legacy_session_pointer_match_go() {
        let hex_of =
            |data: &[u8]| -> String { sha256(data).iter().map(|b| format!("{b:02x}")).collect() };
        assert_eq!(
            hex_of(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_of(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_of(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(state_dir.join("sessions")).unwrap();

        // Exact Go `legacySession` hash vectors (ASCII, BMP non-ASCII, non-BMP surrogate pair, HTML chars).
        for (wt, n, want_hex) in [
            (
                "/tmp/wt",
                1,
                "d9d788d5118c1d9dfb08a9380de2a2babf2f58c211148b9c20ca64aad0c32736",
            ),
            (
                "/tmp/café",
                2,
                "b2b0effb413cae11800fb77ccd102345f690231bda06ac018c4e416267f64e7a",
            ),
            (
                "/tmp/😀",
                3,
                "436c2b320cb9c01d8c0eea6bcb327f58b42b5e74360f84d0d9327d96632e6129",
            ),
            (
                "/tmp/a\"b\\c<>&",
                4,
                "33f6d87ade74f6c9eff7eabd6d5155ac9028df53abed65bc666200c813da1c50",
            ),
        ] {
            let p = legacy_session_launch_path(&state_dir, wt, n);
            assert_eq!(
                p.file_name().unwrap().to_str().unwrap(),
                format!("session-{want_hex}.launch")
            );
        }

        // Absent file returns Ok(None).
        assert_eq!(legacy_session(&state_dir, "/tmp/wt", 1).unwrap(), None);

        // Valid pointer inside <state_dir>/sessions/ succeeds.
        let launch_path = legacy_session_launch_path(&state_dir, "/tmp/wt", 1);
        let valid_target = state_dir.join("sessions").join("old-session.jsonl");
        fs::write(&launch_path, format!("{}\n", valid_target.display())).unwrap();
        assert_eq!(
            legacy_session(&state_dir, "/tmp/wt", 1).unwrap().as_deref(),
            Some(valid_target.to_str().unwrap())
        );

        // Relative path, outside sessions/, traversal, and trailing slash are rejected.
        for bad in [
            "sessions/old.jsonl",
            "/tmp/elsewhere/old.jsonl",
            &format!("{}/sessions/../evil.jsonl", state_dir.display()),
            &format!("{}/sessions/", state_dir.display()),
        ] {
            fs::write(&launch_path, bad).unwrap();
            let err = legacy_session(&state_dir, "/tmp/wt", 1).unwrap_err();
            assert_eq!(err, "invalid saved task session path", "bad={bad:?}");
        }
    }

    #[test]
    fn watch_signal_guard_handles_overlapping_installs_winch_and_stop_signals() {
        let _lock = crate::process::SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        let g1 = WatchSignalGuard::install().expect("install g1");
        let g2 = WatchSignalGuard::install().expect("install g2");

        // Both active guards observe SIGWINCH independently.
        // SAFETY: `SIGNAL_TEST_LOCK` is held and `g1`/`g2` have installed
        // `winch_signal_handler` for `SIGWINCH`.
        assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        assert_eq!(g1.wait(Duration::from_millis(50)), WatchWaitEvent::Resized);
        assert_eq!(g2.wait(Duration::from_millis(50)), WatchWaitEvent::Resized);

        // Dropping g1 must not uninstall SIGWINCH or SIGINT/SIGTERM while g2 is active.
        drop(g1);
        // SAFETY: `SIGNAL_TEST_LOCK` is held and `g2` still keeps
        // `winch_signal_handler` installed for `SIGWINCH`.
        assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        assert_eq!(g2.wait(Duration::from_millis(50)), WatchWaitEvent::Resized);

        // wait_with_done wakes promptly when done_fd closes.
        let (done_r, done_w) = io::pipe().expect("done pipe");
        drop(done_w);
        assert_eq!(
            g2.wait_with_done(Some(Duration::from_secs(1)), Some(done_r.as_raw_fd())),
            WatchWaitEvent::Done
        );

        // Stop signal wakes g2 with Interrupted(SIGTERM).
        // SAFETY: `SIGNAL_TEST_LOCK` is held and `g2` keeps
        // `stop_signal_handler` installed for `SIGTERM`.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        assert_eq!(
            g2.wait(Duration::from_millis(50)),
            WatchWaitEvent::Interrupted(libc::SIGTERM)
        );
        drop(g2);

        // Subsequent install starts clean with no leftover pending signal.
        let g3 = WatchSignalGuard::install().expect("install g3");
        assert_eq!(g3.pending_stop_signal(), None);
        assert_eq!(g3.wait(Duration::from_millis(5)), WatchWaitEvent::Timeout);
        drop(g3);
    }

    #[test]
    fn managed_worker_terminate_never_signals_after_exited_before_reaped() {
        let tmp = TempDir::new().unwrap();
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: Runs in the forked child before `execve` and only invokes
        // async-signal-safe `setsid`, `fcntl(F_GETFD)`, and `close`.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                // Close any unrelated concurrent unit test's non-CLOEXEC
                // descriptors (such as `StateLock::lend`) immediately in the
                // child without touching `Command`'s FD_CLOEXEC error pipe.
                for fd in 3..128 {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags >= 0 && (flags & libc::FD_CLOEXEC) == 0 {
                        let _ = libc::close(fd);
                    }
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let worker = Arc::new(ManagedWorker::new(child.id(), tmp.path().join("run.log")));

        // Simulate the window after `wait_child_nowait` sets `exited = true`
        // and before `child.wait()` completes and sets `reaped = true`.
        {
            let mut guard = worker.state.lock().unwrap();
            guard.exited = true;
        }
        let w_reaper = Arc::clone(&worker);
        let reaper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            let mut guard = w_reaper.state.lock().unwrap();
            guard.reaped = true;
            w_reaper.cvar.notify_all();
        });

        // Grace period (10ms) is shorter than the reap delay (40ms): if
        // `terminate` did not respect `exited`, it would send SIGTERM and
        // escalate to SIGKILL.
        let start = Instant::now();
        worker.terminate(libc::SIGTERM, Duration::from_millis(10));
        let elapsed = start.elapsed();
        reaper.join().unwrap();

        assert!(
            elapsed >= Duration::from_millis(25),
            "terminate should wait until reaped == true, returned after {elapsed:?}"
        );
        // SAFETY: `child` has not been reaped yet, and signal `0` checks
        // process existence without delivering a signal.
        let still_alive = unsafe { libc::kill(pid, 0) == 0 };
        assert!(
            child.try_wait().unwrap().is_none() && still_alive,
            "terminate must not signal process group once exited is true"
        );

        // Clean up the live test child.
        // SAFETY: `child` was spawned with `setsid()` (`pgid == pid`) and has
        // not been reaped yet, so `pid` cannot have been reused before
        // `child.wait()`.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let _ = child.wait();
    }

    #[test]
    fn managed_worker_terminate_races_cleanly_with_fast_exiting_workers() {
        let tmp = TempDir::new().unwrap();
        for i in 0..8 {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            // SAFETY: Runs in the forked child before `execve` and only
            // invokes async-signal-safe `setsid`, `fcntl(F_GETFD)`, and
            // `close`.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    for fd in 3..128 {
                        let flags = libc::fcntl(fd, libc::F_GETFD);
                        if flags >= 0 && (flags & libc::FD_CLOEXEC) == 0 {
                            let _ = libc::close(fd);
                        }
                    }
                    Ok(())
                });
            }
            let child = cmd.spawn().unwrap();
            let worker = Arc::new(ManagedWorker::new(
                child.id(),
                tmp.path().join(format!("run-{i}.log")),
            ));
            let handle = spawn_worker_monitor(child, Arc::clone(&worker), None, None);
            worker.terminate(libc::SIGTERM, Duration::from_millis(50));
            handle.join().unwrap();
            {
                let guard = worker.state.lock().unwrap();
                assert!(guard.exited && guard.reaped);
            }
            match worker.take_result() {
                Ok(()) => {}
                Err((code, _)) => {
                    assert!(
                        code == 128 + libc::SIGTERM || code == 128 + libc::SIGKILL,
                        "unexpected worker exit code {code} on iteration {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn detached_ready_reporter_from_file_and_validated_raw_fd() {
        use std::os::fd::{IntoRawFd, OwnedFd};

        // 1. Safe `from_file` works with both `fs::File` and `OwnedFd`, emits one
        //    JSON line, closes the write end, and ignores subsequent reports.
        let (mut r1, w1) = io::pipe().expect("pipe 1");
        let w1_file = fs::File::from(OwnedFd::from(w1));
        let mut rep1 = DetachedReadyReporter::from_file(w1_file, "/tmp/run-1.log".to_string());
        assert!(!rep1.is_sent());
        rep1.report_success(DetachedLaunch {
            task_id: "TST-1".to_string(),
            title: "Safe file reporter".to_string(),
            topic: "main".to_string(),
            checkout: "/tmp/wt".to_string(),
            session: "/tmp/session.jsonl".to_string(),
            log: rep1.log_path.clone(),
            pid: 42,
        })
        .expect("report_success");
        assert!(rep1.is_sent());
        rep1.report_error(1, "should be ignored");
        let mut buf1 = String::new();
        r1.read_to_string(&mut buf1).expect("read success payload");
        let decoded1: DetachedReady = serde_json::from_str(buf1.trim()).expect("decode success");
        assert!(decoded1.ok);
        assert_eq!(decoded1.launch.as_ref().unwrap().task_id, "TST-1");
        assert_eq!(decoded1.launch.as_ref().unwrap().log, "/tmp/run-1.log");

        // `OwnedFd` also converts directly via `impl Into<fs::File>`.
        let (mut r2, w2) = io::pipe().expect("pipe 2");
        let mut rep2 = DetachedReadyReporter::from_file(OwnedFd::from(w2), String::new());
        rep2.report_error(0, "early failure");
        assert!(rep2.is_sent());
        let mut buf2 = String::new();
        r2.read_to_string(&mut buf2).expect("read error payload");
        let decoded2: DetachedReady = serde_json::from_str(buf2.trim()).expect("decode error");
        assert!(!decoded2.ok);
        assert_eq!(decoded2.exit_code, 1);
        assert_eq!(decoded2.error, "early failure");

        // 2. `from_raw_fd_validated` rejects invalid fd numbers (< 3) before touching syscalls.
        for bad_fd in [-1, 0, 1, 2] {
            // SAFETY: `bad_fd < 3` is rejected immediately before any syscall
            // or ownership adoption (see `# Safety`).
            let err = match unsafe { DetachedReadyReporter::from_raw_fd_validated(bad_fd) } {
                Ok(_) => panic!("expected fd {bad_fd} to be rejected"),
                Err(e) => e,
            };
            assert!(
                err.contains("invalid --ready-fd value"),
                "fd={bad_fd} err={err:?}"
            );
        }

        // 3. `from_raw_fd_validated` adopts an exclusively owned raw FD >= 3,
        //    sets `FD_CLOEXEC`, and delivers readiness cleanly.
        let (mut r3, w3) = io::pipe().expect("pipe 3");
        let raw_w3 = OwnedFd::from(w3).into_raw_fd();
        assert!(raw_w3 >= 3);
        // SAFETY: `raw_w3` is an exclusively owned live pipe write descriptor
        // just released from `OwnedFd::into_raw_fd()`, and `F_GETFD`/`F_SETFD`
        // take no pointer arguments.
        unsafe {
            let flags = libc::fcntl(raw_w3, libc::F_GETFD);
            assert!(flags >= 0);
            assert_eq!(
                libc::fcntl(raw_w3, libc::F_SETFD, flags & !libc::FD_CLOEXEC),
                0
            );
        }
        // SAFETY: `raw_w3 >= 3` is an open pipe descriptor owned exclusively
        // by this test after `into_raw_fd()`, transferring sole ownership to
        // `rep3`.
        let mut rep3 = unsafe { DetachedReadyReporter::from_raw_fd_validated(raw_w3) }
            .expect("adopt valid raw fd");
        // SAFETY: `rep3` is still live and owns `raw_w3`; `F_GETFD` takes no
        // pointer arguments.
        let cloexec_flags = unsafe { libc::fcntl(raw_w3, libc::F_GETFD) };
        assert!(cloexec_flags >= 0);
        assert_ne!(
            cloexec_flags & libc::FD_CLOEXEC,
            0,
            "adopted readiness fd must have FD_CLOEXEC set"
        );
        rep3.report_error(7, "adopted pipe error");
        let mut buf3 = String::new();
        r3.read_to_string(&mut buf3).expect("read adopted payload");
        let decoded3: DetachedReady = serde_json::from_str(buf3.trim()).expect("decode adopted");
        assert!(!decoded3.ok);
        assert_eq!(decoded3.exit_code, 7);
        assert_eq!(decoded3.error, "adopted pipe error");
    }
}
