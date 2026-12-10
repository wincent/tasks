use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::discovery::{
    DiscoveryEnv, OpenHooks, OpenedRepository, lexically_clean, open_fail_closed,
};
use crate::inspect::{
    HeadInfo, read_head, reference_exact, references_with_prefix, try_reference_exact,
};
use crate::state::{StateLock, repo_state_dir};
use crate::store::{Task, TaskStore, format_id, parse_number, parse_topic};
use crate::transactions::{RefTransaction, SignatureEnv, resolve_signatures_from_records};
use crate::worktrees::{add_attached_worktree, list_worktrees, primary_worktree_path};

use super::sessions::{TaskSessionRecord, read_task_session};

pub fn checkout_use_lock_path(state_dir: &Path, id: &str) -> PathBuf {
    state_dir.join(format!("checkout-use-{}.lock", id.to_ascii_lowercase()))
}

pub fn task_branch_name(task_branch_prefix: &str, id: &str) -> String {
    format!("refs/heads/{task_branch_prefix}{}", id.to_ascii_lowercase())
}

/// Parse the task number from a task branch ref such as
/// `refs/heads/task/demo-1` or `refs/heads/task/demo-1-123456` (or the
/// configured `task_branch_prefix`), matching Go's `taskBranchNumber`.
pub fn task_branch_number(prefix: &str, task_branch_prefix: &str, branch: &str) -> Option<usize> {
    let want_prefix = format!(
        "refs/heads/{task_branch_prefix}{}-",
        prefix.to_ascii_lowercase()
    );
    let rest = branch.strip_prefix(&want_prefix)?;
    let number_part = rest.split('-').next()?;
    let (pref_opt, num) = parse_number(number_part).ok()?;
    if pref_opt.is_some() {
        return None;
    }
    Some(num)
}

/// Check whether `branch` belongs to task `id` (either exact
/// `refs/heads/<task_branch_prefix><id>` or collision-free
/// `refs/heads/<task_branch_prefix><id>-<suffix>`).
pub fn is_task_branch_for_id(task_branch_prefix: &str, branch: &str, id: &str) -> bool {
    let want = task_branch_name(task_branch_prefix, id);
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

pub(super) fn is_ancestor(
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
    task_branch_prefix: &str,
    id: &str,
) -> Result<Vec<(String, gix::ObjectId)>, String> {
    let ref_prefix = format!("refs/heads/{task_branch_prefix}");
    let refs = references_with_prefix(opened, &ref_prefix)?;
    let mut matches = Vec::new();
    for (branch, target) in refs {
        if !is_task_branch_for_id(task_branch_prefix, &branch, id) {
            continue;
        }
        let Some(oid) = target.id else {
            continue;
        };
        matches.push((branch, oid));
    }
    Ok(matches)
}

pub(super) fn retained_task_branch(
    opened: &OpenedRepository,
    task_branch_prefix: &str,
    id: &str,
    saved_branch: Option<&str>,
) -> Result<Option<(String, gix::ObjectId)>, String> {
    let matches = retained_task_branches(opened, task_branch_prefix, id)?;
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

fn lookup_destination_ref(
    opened: &OpenedRepository,
    branch: &str,
) -> Result<Option<gix::ObjectId>, String> {
    let dest_ref = format!("refs/heads/{branch}");
    match try_reference_exact(opened, &dest_ref) {
        Ok(Some(found)) => found
            .id
            .map(Some)
            .ok_or_else(|| format!("target branch {branch:?} must not be symbolic")),
        Ok(None) => Ok(None),
        Err(err) => {
            if err.contains("casing mismatch") {
                Err(format!(
                    "local branch {branch:?} changed or does not match the exact branch name"
                ))
            } else {
                Err(format!("read local {branch}: {err}"))
            }
        }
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
    if let Some(id) = lookup_destination_ref(opened, dest_topic)? {
        return Ok(id);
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

    if let Some(id) = lookup_destination_ref(opened, dest_topic)? {
        return Ok(id);
    }

    let dest_ref = format!("refs/heads/{dest_topic}");
    let default_ref = format!("refs/heads/{default_target}");
    let default_id = lookup_destination_ref(opened, default_target)?
        .ok_or_else(|| format!("target branch {default_target:?} does not exist"))?;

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

fn allocate_unique_task_branch(
    opened: &OpenedRepository,
    task_branch_prefix: &str,
    stem: &str,
) -> Result<String, String> {
    for _ in 0..64 {
        let suffix = random_u32_suffix()?;
        let candidate = format!("refs/heads/{task_branch_prefix}{stem}-{suffix}");
        if reference_exact(opened, &candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err(format!("failed to allocate unique task branch for {stem}"))
}

fn reserve_unique_checkout(
    opened: &OpenedRepository,
    parent: &Path,
    task_branch_prefix: &str,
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
                let candidate = format!("refs/heads/{task_branch_prefix}{name}");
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

pub(super) fn resolve_canonical_path(path: &Path) -> Result<PathBuf, String> {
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

    if opened.git_dir == opened.common_dir && opened.work_dir.is_some() {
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
#[allow(clippy::too_many_arguments)]
pub fn find_selected_checkout(
    opened: &OpenedRepository,
    cwd: &Path,
    env: &DiscoveryEnv,
    prefix: &str,
    task_branch_prefix: &str,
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
            .and_then(|b| task_branch_number(prefix, task_branch_prefix, b))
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

    if opened.git_dir == opened.common_dir && opened.work_dir.is_some() {
        if !opened.repo.is_bare() {
            if let Some(ref wd) = opened.work_dir {
                let primary_path = resolve_canonical_path(wd)?;
                if primary_path == selected_canon {
                    let head = read_head(opened)?;
                    if head
                        .branch
                        .as_deref()
                        .and_then(|b| task_branch_number(prefix, task_branch_prefix, b))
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
                    .and_then(|b| task_branch_number(prefix, task_branch_prefix, b))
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
#[allow(clippy::too_many_arguments)]
pub fn find_checkout(
    opened: &OpenedRepository,
    cwd: &Path,
    env: &DiscoveryEnv,
    prefix: &str,
    task_branch_prefix: &str,
    number: usize,
    selected: Option<&Path>,
    saved: Option<&TaskSessionRecord>,
) -> Result<Option<TaskCheckout>, String> {
    if let Some(sel) = selected {
        return find_selected_checkout(opened, cwd, env, prefix, task_branch_prefix, number, sel)
            .map(Some);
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
            .and_then(|b| task_branch_number(prefix, task_branch_prefix, b))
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
/// branch for `id` (`refs/heads/<task_branch_prefix><id>` or
/// `refs/heads/<task_branch_prefix><id>-<suffix>`), if any. Returns `("", path)`
/// for the primary checkout or `(name, path)` for a linked worktree.
pub fn find_task_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    task_branch_prefix: &str,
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
    Ok(find_checkout(
        opened,
        cwd,
        env,
        prefix,
        task_branch_prefix,
        number,
        None,
        saved.as_ref(),
    )?
    .map(|c| (c.name.unwrap_or_default(), c.work_dir)))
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
    let task_branch_prefix = &store.config.task_branch_prefix;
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
        task_branch_prefix,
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
    let retained_list = retained_task_branches(opened, task_branch_prefix, &id)?;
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
    if let Some((ret_branch, ret_id)) =
        saved_branch.and_then(|sb| retained_list.iter().find(|(b, _)| b == sb))
    {
        if !is_ancestor(opened, *ret_id, base_id)? {
            existing_branch = Some(ret_branch.clone());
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
                let candidate = task_branch_name(task_branch_prefix, &id);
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
                            let fresh_branch =
                                allocate_unique_task_branch(opened, task_branch_prefix, &stem)?;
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
    let (name, wt_path, branch) = reserve_unique_checkout(
        opened,
        &parent,
        task_branch_prefix,
        &stem,
        existing_branch.as_deref(),
    )?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::TempDir;

    #[test]
    fn task_branch_number_and_id_matching_cover_exact_and_suffixed_branches() {
        assert_eq!(
            task_branch_name("task/", "TASKS-318"),
            "refs/heads/task/tasks-318"
        );
        assert_eq!(
            task_branch_name("Greg-Hurrell/", "FOO-10"),
            "refs/heads/Greg-Hurrell/foo-10"
        );
        assert_eq!(
            task_branch_name("greg-hurrell-", "FOO-10"),
            "refs/heads/greg-hurrell-foo-10"
        );

        assert_eq!(
            task_branch_number("TASKS", "task/", "refs/heads/task/tasks-318"),
            Some(318)
        );
        assert_eq!(
            task_branch_number("TASKS", "task/", "refs/heads/task/tasks-318-2051813783"),
            Some(318)
        );
        assert_eq!(
            task_branch_number("TASKS", "task/", "refs/heads/task/tasks-318-alt-2"),
            Some(318)
        );
        assert_eq!(
            task_branch_number("TASKS", "task/", "refs/heads/task/tasks-0318"),
            None
        );
        assert_eq!(
            task_branch_number("TASKS", "task/", "refs/heads/task/tasks-318a"),
            None
        );
        assert_eq!(
            task_branch_number("TASKS", "task/", "refs/heads/task/tasks-318/sub"),
            None
        );
        assert_eq!(
            task_branch_number("TASKS", "task/", "refs/heads/task/other-318"),
            None
        );
        assert_eq!(
            task_branch_number("TASKS", "task/", "refs/heads/main"),
            None
        );

        // Custom slash and hyphen prefixes (with exact configured casing and no legacy task/ fallback).
        assert_eq!(
            task_branch_number(
                "FOO",
                "Greg-Hurrell/",
                "refs/heads/Greg-Hurrell/foo-10-3765155700"
            ),
            Some(10)
        );
        assert_eq!(
            task_branch_number("FOO", "Greg-Hurrell/", "refs/heads/Greg-Hurrell/foo-10"),
            Some(10)
        );
        assert_eq!(
            task_branch_number("FOO", "Greg-Hurrell/", "refs/heads/Greg-Hurrell/my-feature"),
            None
        );
        assert_eq!(
            task_branch_number("FOO", "Greg-Hurrell/", "refs/heads/task/foo-10"),
            None
        );
        assert_eq!(
            task_branch_number("FOO", "Greg-Hurrell/", "refs/heads/greg-hurrell/foo-10"),
            None
        );
        assert_eq!(
            task_branch_number(
                "FOO",
                "greg-hurrell-",
                "refs/heads/greg-hurrell-foo-10-3765155700"
            ),
            Some(10)
        );
        assert_eq!(
            task_branch_number("FOO", "greg-hurrell-", "refs/heads/greg-hurrell-foo-10"),
            Some(10)
        );
        assert_eq!(
            task_branch_number("FOO", "greg-hurrell-", "refs/heads/greg-hurrell-my-feature"),
            None
        );
        assert_eq!(
            task_branch_number("FOO", "a/b/", "refs/heads/a/b/foo-42-99"),
            Some(42)
        );
        assert_eq!(
            task_branch_number("FOO", "a/b-", "refs/heads/a/b-foo-42-99"),
            Some(42)
        );

        assert!(is_task_branch_for_id(
            "task/",
            "refs/heads/task/tasks-318",
            "TASKS-318"
        ));
        assert!(is_task_branch_for_id(
            "task/",
            "refs/heads/task/tasks-318-2051813783",
            "TASKS-318"
        ));
        assert!(!is_task_branch_for_id(
            "task/",
            "refs/heads/task/tasks-3180",
            "TASKS-318"
        ));
        assert!(!is_task_branch_for_id(
            "task/",
            "refs/heads/task/tasks-318/sub",
            "TASKS-318"
        ));
        assert!(!is_task_branch_for_id(
            "task/",
            "refs/heads/task/other-318",
            "TASKS-318"
        ));
        assert!(is_task_branch_for_id(
            "Greg-Hurrell/",
            "refs/heads/Greg-Hurrell/foo-10",
            "FOO-10"
        ));
        assert!(is_task_branch_for_id(
            "Greg-Hurrell/",
            "refs/heads/Greg-Hurrell/foo-10-3765155700",
            "FOO-10"
        ));
        assert!(!is_task_branch_for_id(
            "Greg-Hurrell/",
            "refs/heads/task/foo-10",
            "FOO-10"
        ));
        assert!(is_task_branch_for_id(
            "greg-hurrell-",
            "refs/heads/greg-hurrell-foo-10-123",
            "FOO-10"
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
    fn resolve_existing_prefix_canonicalizes_existing_and_missing_suffixes() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let real_dir = tmp.path().join("real");
        fs::create_dir(&real_dir).unwrap();
        let real_canon = fs::canonicalize(&real_dir).unwrap();
        let link_dir = tmp.path().join("link");
        symlink(&real_dir, &link_dir).unwrap();

        // Existing path through symlink resolves canonically.
        assert_eq!(resolve_existing_prefix(&link_dir), real_canon);

        // Missing nested suffix under symlinked existing parent resolves the parent canonically.
        let missing = link_dir.join("gone").join("leaf");
        assert_eq!(
            resolve_existing_prefix(&missing),
            real_canon.join("gone").join("leaf")
        );

        // Relative nonexistent path falls back to lexical cleaning.
        assert_eq!(
            resolve_existing_prefix(Path::new("nonexistent_root_xyz/./a/../b")),
            PathBuf::from("nonexistent_root_xyz/b")
        );
    }

    #[test]
    fn allocate_unique_task_branch_generates_non_colliding_branch_ref() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let run = |args: &[&str]| {
            crate::test_git::run_git(&repo, args);
        };
        run(&["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "hi\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "init"]);
        run(&["branch", "task/tasks-1"]);

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

        let branch = allocate_unique_task_branch(&opened, "task/", "tasks-1").unwrap();
        assert!(
            branch.starts_with("refs/heads/task/tasks-1-"),
            "unexpected branch name: {branch}"
        );
        assert!(reference_exact(&opened, &branch).is_err());

        let custom_slash =
            allocate_unique_task_branch(&opened, "Greg-Hurrell/", "tasks-1").unwrap();
        assert!(
            custom_slash.starts_with("refs/heads/Greg-Hurrell/tasks-1-"),
            "unexpected branch name: {custom_slash}"
        );

        let custom_dash = allocate_unique_task_branch(&opened, "greg-hurrell-", "tasks-1").unwrap();
        assert!(
            custom_dash.starts_with("refs/heads/greg-hurrell-tasks-1-"),
            "unexpected branch name: {custom_dash}"
        );
    }
}
