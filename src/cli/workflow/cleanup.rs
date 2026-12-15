use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::discovery::{
    DiscoveryEnv, OpenHooks, OpenedRepository, lexically_clean, open_fail_closed,
};
use crate::inspect::{
    ExpectedWorktreePaths, HeadInfo, read_head, reference_exact, references_with_prefix,
    remove_worktree_with_cwd, verify_worktree_removable,
};
use crate::safe_fs::{SafeFsError, read_bounded_regular_file};
use crate::state::{
    LockError, StateLock, ensure_state_dir, probe_any_lock_held, probe_lock_held, repo_state_dir,
    validate_existing_state_dir,
};
use crate::store::{
    BRANCH as STORE_BRANCH, BatchTicketReader, Task, TaskStore, format_id, metadata_lock_path,
    resolve_task_destination, validate_destination_name,
};
use crate::terminal::Presentation;
use crate::transactions::{RefTransaction, SignatureEnv, merge_would_keep_tree};
use crate::worktrees::{WorktreeInfo, list_worktrees, primary_worktree_path};

use super::paths::PathFormatter;
use super::sessions::{acquire_task_lock, task_lock_path};
use super::worktrees::{
    TaskCheckout, checkout_use_lock_path, resolve_canonical_path, task_branch_number,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReservationKind {
    CheckedOut,
    RebaseHead,
    RebaseUpdate,
    Bisect,
}

impl ReservationKind {
    fn err(self, path: &Path, paths: &PathFormatter) -> String {
        let disp = paths.format_path(path);
        match self {
            ReservationKind::CheckedOut => format!("still checked out at {disp}"),
            ReservationKind::RebaseHead => format!("rebase at {disp} still uses the branch"),
            ReservationKind::RebaseUpdate => format!("rebase at {disp} will update the branch"),
            ReservationKind::Bisect => format!("bisect at {disp} still uses the branch"),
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

fn collect_branch_reservations(
    entries: &[TaskCheckout],
    paths: &PathFormatter,
) -> BranchReservations {
    let mut res = BranchReservations::default();
    let global = inspect_branch_reservations(entries, paths, &mut |branch, kind, path| {
        res.by_branch
            .entry(branch.to_owned())
            .or_insert_with(|| kind.err(path, paths));
        false
    });
    res.global = global.err();
    res
}

fn check_branch_reservations(
    entries: &[TaskCheckout],
    name: &str,
    paths: &PathFormatter,
) -> Result<(), String> {
    let mut matched: Option<String> = None;
    let err = inspect_branch_reservations(entries, paths, &mut |branch, kind, path| {
        if branch == name {
            matched = Some(kind.err(path, paths));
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

fn read_branch_reservation(path: &Path, paths: &PathFormatter) -> Result<Option<Vec<u8>>, String> {
    match read_bounded_regular_file(path, true, MAX_RESERVATION_BYTES) {
        Ok((data, _)) => Ok(Some(data)),
        Err(SafeFsError::NotFound) => Ok(None),
        Err(SafeFsError::NotRegularFile) => Err(format!(
            "cannot inspect branch reservation at {}",
            paths.format_path(path)
        )),
        Err(e) => Err(format!(
            "read branch reservation at {}: {e}",
            paths.format_path(path)
        )),
    }
}

fn inspect_rebase_updates(
    dir: &Path,
    paths: &PathFormatter,
    reserve: &mut dyn FnMut(&str, ReservationKind, &Path) -> bool,
) -> Result<bool, String> {
    let path = dir.join("update-refs");
    let Some(data) = read_branch_reservation(&path, paths)? else {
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
            paths.format_path(&path)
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
    paths: &PathFormatter,
    reserve: &mut dyn FnMut(&str, ReservationKind, &Path) -> bool,
) -> Result<(), String> {
    for entry in entries {
        if entry.invalid_reason.is_some() {
            return Err(format!(
                "cannot check branch use in invalid worktree {}; inspect `git worktree list`",
                paths.format_path(&entry.work_dir)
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
                return Err(format!(
                    "cannot inspect rebase state at {}",
                    paths.format_path(&dir)
                ));
            }
            let head_path = dir.join("head-name");
            let data = read_branch_reservation(&head_path, paths)?.ok_or_else(|| {
                format!(
                    "cannot determine the rebase branch at {}",
                    paths.format_path(&entry.work_dir)
                )
            })?;
            let head_raw = String::from_utf8_lossy(&data);
            let head = head_raw.trim();
            if !head.starts_with("refs/heads/") && head != "detached HEAD" {
                return Err(format!(
                    "cannot determine the rebase branch at {}",
                    paths.format_path(&entry.work_dir)
                ));
            }
            if head != "detached HEAD"
                && reserve(head, ReservationKind::RebaseHead, &entry.work_dir)
            {
                return Ok(());
            }
            if inspect_rebase_updates(&dir, paths, reserve)? {
                return Ok(());
            }
        }
        let bisect_path = entry.git_dir.join("BISECT_START");
        let Some(data) = read_branch_reservation(&bisect_path, paths)? else {
            continue;
        };
        let start_raw = String::from_utf8_lossy(&data);
        let start = start_raw.trim();
        if start.is_empty() || start.chars().any(|c| matches!(c, ' ' | '\t' | '\r' | '\n')) {
            return Err(format!(
                "cannot determine the bisect branch at {}",
                paths.format_path(&entry.work_dir)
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
    validate_destination_name(
        &default_target,
        &store.config.prefix,
        &store.config.task_branch_prefix,
    )?;
    let mut target = CleanupTarget {
        destination: default_target.clone(),
        default_target: default_target.clone(),
        metadata: head_id,
    };

    if let Some(task) = store.read_optional(number)? {
        let rel = store.relative_path(&task);
        store.require_clean(&[&rel])?;
        target.destination = resolve_task_destination(&task, &store.config)?;
    }

    // Pin the revision even when no record exists: a commit can add one.
    let current = store.current_head_id()?;
    if current != head_id {
        return Err("task metadata changed during destination selection; retry".to_string());
    }
    Ok(target)
}

fn cleanup_destinations_with_store(
    store: &TaskStore<'_>,
    numbers: &[usize],
) -> Result<HashMap<usize, Result<CleanupTarget, String>>, String> {
    if numbers.is_empty() {
        return Ok(HashMap::new());
    }
    let head_id = store.current_head_id()?;
    let default_target = store.config.default_target_branch.clone();
    validate_destination_name(
        &default_target,
        &store.config.prefix,
        &store.config.task_branch_prefix,
    )?;

    let unique: BTreeSet<usize> = numbers.iter().copied().collect();
    let mut reader = BatchTicketReader::new(store, unique.iter().copied());
    let mut results: HashMap<usize, Result<CleanupTarget, String>> =
        HashMap::with_capacity(unique.len());
    let mut read_tasks: Vec<(usize, Task, String)> = Vec::new();

    for number in unique {
        match reader.read_optional(number) {
            Ok(Some(task)) => {
                let rel = store.relative_path(&task);
                read_tasks.push((number, task, rel));
            }
            Ok(None) => {
                results.insert(
                    number,
                    Ok(CleanupTarget {
                        destination: default_target.clone(),
                        default_target: default_target.clone(),
                        metadata: head_id,
                    }),
                );
            }
            Err(e) => {
                results.insert(number, Err(e));
            }
        }
    }

    if !read_tasks.is_empty() {
        let all_rel_paths: Vec<&str> = read_tasks.iter().map(|(_, _, rel)| rel.as_str()).collect();
        let clean_res = store.check_paths_clean(&all_rel_paths);
        for (number, task, rel) in read_tasks {
            let outcome = match &clean_res {
                Err(global_err) => Err(global_err.clone()),
                Ok(path_errors) => {
                    if let Some(err) = path_errors.get(&rel) {
                        Err(err.clone())
                    } else {
                        resolve_task_destination(&task, &store.config).map(|destination| {
                            CleanupTarget {
                                destination,
                                default_target: default_target.clone(),
                                metadata: head_id,
                            }
                        })
                    }
                }
            };
            results.insert(number, outcome);
        }
    }

    // Pin the revision even when no record exists: a commit can add one.
    let pin_err = match store.current_head_id() {
        Ok(current) if current == head_id => None,
        Ok(_) => Some("task metadata changed during destination selection; retry".to_string()),
        Err(e) => Some(e),
    };
    if let Some(err) = pin_err {
        for outcome in results.values_mut() {
            if outcome.is_ok() {
                *outcome = Err(err.clone());
            }
        }
    }

    Ok(results)
}

fn list_checkouts_for_cleanup(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
) -> Result<Vec<TaskCheckout>, String> {
    list_checkouts_with_worktrees_for_cleanup(opened, env).map(|(entries, _)| entries)
}

fn list_checkouts_with_worktrees_for_cleanup(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
) -> Result<(Vec<TaskCheckout>, Vec<WorktreeInfo>), String> {
    let trees = list_worktrees(opened)?;
    let mut primary: Option<TaskCheckout> = None;

    if opened.git_dir == opened.common_dir && opened.work_dir.is_some() {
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
    for wt in &trees {
        let clean_wt_path = lexically_clean(&wt.path);
        if let Some(ref reason) = wt.invalid_reason {
            linked.push(TaskCheckout {
                name: Some(wt.name.clone()),
                work_dir: clean_wt_path,
                git_dir: PathBuf::new(),
                common_dir: opened.common_dir.clone(),
                head: HeadInfo {
                    branch: None,
                    id: None,
                },
                locked: wt.locked,
                invalid_reason: Some(reason.clone()),
            });
            continue;
        }
        let expected_git_dir =
            match resolve_canonical_path(&opened.common_dir.join("worktrees").join(&wt.name)) {
                Ok(p) => p,
                Err(e) => {
                    linked.push(TaskCheckout {
                        name: Some(wt.name.clone()),
                        work_dir: clean_wt_path,
                        git_dir: PathBuf::new(),
                        common_dir: opened.common_dir.clone(),
                        head: HeadInfo {
                            branch: None,
                            id: None,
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
                    name: Some(wt.name.clone()),
                    work_dir: clean_wt_path,
                    git_dir: PathBuf::new(),
                    common_dir: opened.common_dir.clone(),
                    head: HeadInfo {
                        branch: None,
                        id: None,
                    },
                    locked: wt.locked,
                    invalid_reason: Some(e),
                });
                continue;
            }
        };
        if wt_open.common_dir != opened.common_dir || wt_open.git_dir != expected_git_dir {
            linked.push(TaskCheckout {
                name: Some(wt.name.clone()),
                work_dir: clean_wt_path,
                git_dir: PathBuf::new(),
                common_dir: opened.common_dir.clone(),
                head: HeadInfo {
                    branch: None,
                    id: None,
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
        let work_dir = lexically_clean(&wt_open.work_dir.unwrap_or_else(|| wt.path.clone()));
        linked.push(TaskCheckout {
            name: Some(wt.name.clone()),
            work_dir,
            git_dir: wt_open.git_dir,
            common_dir: wt_open.common_dir,
            head,
            locked: wt.locked,
            invalid_reason: None,
        });
    }

    // Sort linked worktrees by cleaned worktree path.
    linked.sort_by(|a, b| a.work_dir.cmp(&b.work_dir));

    let mut result = Vec::with_capacity(linked.len() + usize::from(primary.is_some()));
    if let Some(p) = primary {
        result.push(p);
    }
    result.extend(linked);
    Ok((result, trees))
}

fn destination_checkout_from_entries<'a>(
    entries: &'a [TaskCheckout],
    dest: &str,
    paths: &PathFormatter,
) -> Result<Option<&'a TaskCheckout>, String> {
    let dest_ref = format!("refs/heads/{dest}");
    let mut found: Option<&TaskCheckout> = None;
    for entry in entries {
        if entry.invalid_reason.is_some() {
            return Err(format!(
                "cannot locate {dest} with invalid checkout {}; inspect `git worktree list`",
                paths.format_path(&entry.work_dir)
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
            if target.symbolic {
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

fn is_cleanup_ancestor(
    opened: &OpenedRepository,
    source: gix::ObjectId,
    dest_tip: gix::ObjectId,
) -> bool {
    if dest_tip == source {
        return true;
    }
    matches!(opened.repo.merge_base(dest_tip, source), Ok(Some(mb)) if mb.detach() == source)
}

fn check_cleanup_tree_integrated(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    source: gix::ObjectId,
    dest_tip: gix::ObjectId,
    dest: &str,
    entries: &[TaskCheckout],
    paths: &PathFormatter,
) -> Result<bool, String> {
    let dest_ref = format!("refs/heads/{dest}");
    if let Some(entry) = destination_checkout_from_entries(entries, dest, paths)? {
        let dest_open = open_fail_closed(&entry.work_dir, env, &OpenHooks::default())?;
        if dest_open.git_dir != entry.git_dir || dest_open.common_dir != entry.common_dir {
            return Err(format!("local {dest} changed during cleanup"));
        }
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
    paths: PathFormatter,
    apply: bool,
    preview_entries: Vec<TaskCheckout>,
    preview_worktrees: Option<Vec<WorktreeInfo>>,
    preview_candidate_numbers: Vec<usize>,
    preview_targets_preloaded: bool,
    preview_store: Option<Result<TaskStore<'a>, String>>,
    targets: HashMap<usize, Result<CleanupTarget, String>>,
    tips: HashMap<(String, String), Result<gix::ObjectId, String>>,
    integrated: HashMap<(gix::ObjectId, gix::ObjectId, String), bool>,
    preview_topics: Option<Result<TopicIndex, String>>,
    committed_topics: HashMap<gix::ObjectId, Result<TopicIndex, String>>,
    preview_reservations: Option<BranchReservations>,
}

impl<'a> CleanupPass<'a> {
    fn new(
        opened: &'a OpenedRepository,
        env: &'a DiscoveryEnv,
        cwd: &Path,
        apply: bool,
        entries: Vec<TaskCheckout>,
    ) -> Self {
        Self {
            opened,
            env,
            paths: PathFormatter::for_env(cwd, env),
            apply,
            preview_entries: entries,
            preview_worktrees: None,
            preview_candidate_numbers: Vec::new(),
            preview_targets_preloaded: false,
            preview_store: None,
            targets: HashMap::new(),
            tips: HashMap::new(),
            integrated: HashMap::new(),
            preview_topics: None,
            committed_topics: HashMap::new(),
            preview_reservations: None,
        }
    }

    fn set_preview_worktrees(&mut self, trees: Vec<WorktreeInfo>) {
        self.preview_worktrees = Some(trees);
    }

    fn set_preview_candidate_numbers(&mut self, numbers: Vec<usize>) {
        self.preview_candidate_numbers = numbers;
    }

    fn preview_worktrees(&mut self) -> Result<&[WorktreeInfo], String> {
        if self.preview_worktrees.is_none() {
            self.preview_worktrees = Some(list_worktrees(self.opened)?);
        }
        Ok(self.preview_worktrees.as_deref().unwrap())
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
        if !self.preview_targets_preloaded {
            self.preview_targets_preloaded = true;
            if !self.preview_candidate_numbers.is_empty() {
                let nums = std::mem::take(&mut self.preview_candidate_numbers);
                let preloaded = match self.preview_store() {
                    Ok(store) => cleanup_destinations_with_store(store, &nums),
                    Err(e) => Err(e),
                };
                match preloaded {
                    Ok(map) => self.targets.extend(map),
                    Err(e) => {
                        for n in nums {
                            self.targets.insert(n, Err(e.clone()));
                        }
                    }
                }
            }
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

    fn cleanup_tree_integrated(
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
            let ok = check_cleanup_tree_integrated(
                self.opened,
                self.env,
                source,
                dest_tip,
                dest,
                &self.preview_entries,
                &self.paths,
            )?;
            self.integrated.insert(key, ok);
            return Ok(ok);
        }
        let fresh = list_checkouts_for_cleanup(self.opened, self.env)?;
        check_cleanup_tree_integrated(
            self.opened,
            self.env,
            source,
            dest_tip,
            dest,
            &fresh,
            &self.paths,
        )
    }

    fn cleanup_integrated(
        &mut self,
        source: gix::ObjectId,
        dest_tip: gix::ObjectId,
        dest: &str,
    ) -> Result<bool, String> {
        if is_cleanup_ancestor(self.opened, source, dest_tip) {
            return Ok(true);
        }
        self.cleanup_tree_integrated(source, dest_tip, dest)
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

    fn verify_apply_metadata(
        &mut self,
        number: usize,
        selected: &CleanupTarget,
        ref_name: &str,
    ) -> Result<(), String> {
        let fresh_store = TaskStore::open(self.opened, self.env)?;
        let reverified = cleanup_destination_with_store(&fresh_store, number)?;
        if reverified != *selected {
            if reverified.destination != selected.destination {
                return Err(format!(
                    "task destination changed from {:?} to {:?} during cleanup; retry",
                    selected.destination, reverified.destination
                ));
            }
            return Err("task metadata changed during cleanup; retry".to_string());
        }
        self.require_unrecorded_destination_apply(&fresh_store, selected.metadata, ref_name)
    }

    fn require_unrecorded_destination_apply(
        &mut self,
        store: &TaskStore<'_>,
        expected_metadata: gix::ObjectId,
        ref_name: &str,
    ) -> Result<(), String> {
        let head_id = store
            .current_head_id()
            .map_err(|e| format!("cannot verify task destinations: {e}"))?;
        if head_id != expected_metadata {
            return Err(
                "cannot verify task destinations: task metadata changed during cleanup; retry"
                    .to_string(),
            );
        }
        let committed = self.committed_topics.entry(head_id).or_insert_with(|| {
            store
                .committed_topics_at(head_id)
                .map(|raw| TopicIndex::from_topics(&raw))
                .map_err(|e| format!("cannot verify task destinations: {e}"))
        });
        match committed {
            Ok(idx) => idx.check(ref_name)?,
            Err(e) => return Err(e.clone()),
        }
        let working = store
            .working_topics()
            .map_err(|e| format!("cannot verify task destinations: {e}"))?;
        check_unrecorded_destination(&working, ref_name)
    }

    fn check_preview_branch_reservations(
        &mut self,
        retained: &[TaskCheckout],
        ref_name: &str,
    ) -> Result<(), String> {
        if self.preview_reservations.is_none() {
            self.preview_reservations = Some(collect_branch_reservations(retained, &self.paths));
        }
        self.preview_reservations.as_ref().unwrap().check(ref_name)
    }
}

fn verify_non_ancestor_integrated(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    source: gix::ObjectId,
    dest_tip: gix::ObjectId,
    dest: &str,
    entries: &[TaskCheckout],
    paths: &PathFormatter,
) -> Result<(), String> {
    if !check_cleanup_tree_integrated(opened, env, source, dest_tip, dest, entries, paths)? {
        return Err(format!("branch is not merged into local {dest}"));
    }
    Ok(())
}

fn verify_final_branch_reservations_with_hook(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    initial: &[TaskCheckout],
    name: &str,
    paths: &PathFormatter,
    before_markers: &mut impl FnMut(),
) -> Result<(), String> {
    before_markers();
    check_branch_reservations(initial, name, paths)?;
    let recheck = list_checkouts_for_cleanup(opened, env)?;
    if recheck != initial {
        return Err(
            "worktree HEAD or registration changed during branch reservation check; retry"
                .to_string(),
        );
    }
    check_branch_reservations(&recheck, name, paths)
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
    clean_merged_worktree_with_hook(
        opened,
        env,
        state_dir,
        entry,
        cwd,
        prefix,
        number,
        selected,
        apply,
        pass,
        &mut || {},
    )
}

#[allow(clippy::too_many_arguments)]
fn clean_merged_worktree_with_hook(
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
    after_lock_refs: &mut impl FnMut(),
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
    let is_ancestor = is_cleanup_ancestor(opened, head_id, base);
    if !is_ancestor && !pass.cleanup_tree_integrated(head_id, base, &selected.destination)? {
        return Err(format!(
            "branch is not merged into local {}",
            selected.destination
        ));
    }

    let id = format_id(prefix, number);
    let lease_path = checkout_use_lock_path(state_dir, &id);
    let exp_paths = ExpectedWorktreePaths {
        git_dir: entry.git_dir.clone(),
        common_dir: entry.common_dir.clone(),
        work_dir: entry.work_dir.clone(),
    };
    if !apply {
        let held = probe_any_lock_held(&lease_path).map_err(|e| e.to_string())?;
        if held {
            return Err("checkout is in use by tasks sh or cleanup".to_string());
        }
        pass.require_unrecorded_destination_preview(branch)?;
        let trees = pass.preview_worktrees()?;
        return verify_worktree_removable(
            opened,
            env,
            wt_name,
            &exp_paths,
            &entry.head,
            true,
            trees,
            &target,
            &exp_clean,
        );
    }

    // Serialize removal with tasks merges and keep out new shell commands
    // until remove_worktree_with_cwd has rechecked and pruned the registration.
    let _lease = StateLock::try_exclusive(&lease_path).map_err(|e| match e {
        LockError::Busy => "checkout is in use by tasks sh or cleanup".to_string(),
        LockError::Io(m) => m,
    })?;
    let _merge_lock =
        StateLock::try_exclusive(&state_dir.join("merge.lock")).map_err(|e| e.to_string())?;
    let _metadata_lock = StateLock::acquire_with_timeout(
        &metadata_lock_path(&opened.common_dir),
        Duration::from_secs(30),
    )
    .map_err(|e| e.to_string())?;
    let dest_ref = format!("refs/heads/{}", selected.destination);
    let mut expected = BTreeMap::new();
    expected.insert(branch.clone(), Some(head_id));
    expected.insert(dest_ref, Some(base));
    expected.insert(STORE_BRANCH.to_string(), Some(selected.metadata));
    let _refs = RefTransaction::lock_refs(opened, &expected).map_err(|e| e.to_string())?;
    after_lock_refs();
    pass.verify_apply_metadata(number, selected, branch)?;
    if !is_ancestor {
        let fresh = list_checkouts_for_cleanup(opened, env)?;
        verify_non_ancestor_integrated(
            opened,
            env,
            head_id,
            base,
            &selected.destination,
            &fresh,
            &pass.paths,
        )?;
        let recheck = list_checkouts_for_cleanup(opened, env)?;
        if destination_checkout_from_entries(&recheck, &selected.destination, &pass.paths)?
            != destination_checkout_from_entries(&fresh, &selected.destination, &pass.paths)?
        {
            return Err(format!(
                "local {} changed during cleanup",
                selected.destination
            ));
        }
    }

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

fn preview_merged_branch(
    name: &str,
    target: &crate::inspect::RefTarget,
    retained: &[TaskCheckout],
    selected: &CleanupTarget,
    pass: &mut CleanupPass<'_>,
) -> Result<(), String> {
    if target.symbolic {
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
    pass.require_unrecorded_destination_preview(name)?;
    pass.check_preview_branch_reservations(retained, name)
}

struct Pass2Branch<'a> {
    name: &'a str,
    target_ref: &'a crate::inspect::RefTarget,
    number: usize,
}

struct EligibleBranch<'a> {
    name: &'a str,
    number: usize,
    ref_id: gix::ObjectId,
    tip: gix::ObjectId,
    is_ancestor: bool,
    selected: CleanupTarget,
}

enum PreflightOutcome<'a> {
    Keep(String),
    Eligible(EligibleBranch<'a>),
}

fn emit_pass2_outcome(
    name: &str,
    outcome: &Result<(), String>,
    out: &mut dyn Write,
    out_pres: Presentation,
) {
    let short = name.strip_prefix("refs/heads/").unwrap_or(name);
    let label = format!("branch {short}");
    let display = out_pres.inline(&label);
    match outcome {
        Err(reason) => {
            let _ = writeln!(out, "Keep {display}: {}", out_pres.text(reason));
        }
        Ok(()) => {
            let _ = writeln!(out, "Removed {display}");
        }
    }
}

fn verify_and_delete_branch_with_hooks(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    cand: &EligibleBranch<'_>,
    pass: &mut CleanupPass<'_>,
    after_prepare: &mut impl FnMut(&str),
    before_reservation_markers: &mut impl FnMut(&str),
) -> Result<(), String> {
    // Keep the merge check, destination metadata, destination protection, and
    // branch reservations valid inside the prepared ref transaction (ADR-0009).
    let dest_ref = format!("refs/heads/{}", cand.selected.destination);
    let mut expected = BTreeMap::new();
    expected.insert(cand.name.to_owned(), Some(cand.ref_id));
    expected.insert(dest_ref, Some(cand.tip));
    expected.insert(STORE_BRANCH.to_string(), Some(cand.selected.metadata));
    let tx = RefTransaction::prepare(opened, Some(cand.name), None, &expected, None, "")
        .map_err(|e| e.to_string())?;
    after_prepare(cand.name);
    pass.verify_apply_metadata(cand.number, &cand.selected, cand.name)?;
    let fresh = list_checkouts_for_cleanup(opened, env)?;
    if !cand.is_ancestor {
        verify_non_ancestor_integrated(
            opened,
            env,
            cand.ref_id,
            cand.tip,
            &cand.selected.destination,
            &fresh,
            &pass.paths,
        )?;
    }
    verify_final_branch_reservations_with_hook(
        opened,
        env,
        &fresh,
        cand.name,
        &pass.paths,
        &mut || before_reservation_markers(cand.name),
    )?;
    tx.commit().map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn run_apply_branch_pass(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    state_dir: &Path,
    prefix: &str,
    task_branch_prefix: &str,
    branches: &[(String, crate::inspect::RefTarget)],
    pass: &mut CleanupPass<'_>,
    out: &mut dyn Write,
    out_pres: Presentation,
) {
    run_apply_branch_pass_with_hooks(
        opened,
        env,
        state_dir,
        prefix,
        task_branch_prefix,
        branches,
        pass,
        out,
        out_pres,
        &mut || {},
        &mut |_| {},
        &mut |_| {},
    );
}

#[allow(clippy::too_many_arguments)]
fn run_apply_branch_pass_with_hooks(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    state_dir: &Path,
    prefix: &str,
    task_branch_prefix: &str,
    branches: &[(String, crate::inspect::RefTarget)],
    pass: &mut CleanupPass<'_>,
    out: &mut dyn Write,
    out_pres: Presentation,
    after_preflight: &mut impl FnMut(),
    after_prepare: &mut impl FnMut(&str),
    before_reservation_markers: &mut impl FnMut(&str),
) {
    let candidates: Vec<Pass2Branch<'_>> = branches
        .iter()
        .filter_map(|(name, target_ref)| {
            task_branch_number(prefix, task_branch_prefix, name).map(|number| Pass2Branch {
                name: name.as_str(),
                target_ref,
                number,
            })
        })
        .collect();
    if candidates.is_empty() {
        return;
    }

    // Step 1: Speculative unlocked preflight — batched destination selection
    // and ancestry/effective-merge filtering. No deletion relies on this
    // preflight alone; every surviving branch revalidates mutable state inside
    // its prepared ref transaction in Step 2.
    let preflight_numbers: Vec<usize> = candidates
        .iter()
        .map(|c| c.number)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let preflight_targets = match TaskStore::open(opened, env) {
        Ok(store) => cleanup_destinations_with_store(&store, &preflight_numbers),
        Err(e) => Err(e),
    };
    let dest_map = match preflight_targets {
        Ok(map) => map,
        Err(e) => {
            for cand in &candidates {
                emit_pass2_outcome(cand.name, &Err(e.clone()), out, out_pres);
            }
            return;
        }
    };

    let mut tip_cache: HashMap<(String, String), Result<gix::ObjectId, String>> = HashMap::new();
    let mut preflight_checkouts: Option<Result<Vec<TaskCheckout>, String>> = None;
    let mut preflight: Vec<PreflightOutcome<'_>> = Vec::with_capacity(candidates.len());

    for cand in &candidates {
        let selected = match dest_map.get(&cand.number) {
            Some(Ok(target)) => target.clone(),
            Some(Err(e)) => {
                preflight.push(PreflightOutcome::Keep(e.clone()));
                continue;
            }
            None => unreachable!("all candidate task numbers were preflighted"),
        };
        if cand.target_ref.symbolic {
            preflight.push(PreflightOutcome::Keep(
                "symbolic branch refs are protected".to_string(),
            ));
            continue;
        }
        let Some(ref_id) = cand.target_ref.id else {
            preflight.push(PreflightOutcome::Keep(
                "symbolic branch refs are protected".to_string(),
            ));
            continue;
        };
        let tip_key = (
            selected.destination.clone(),
            selected.default_target.clone(),
        );
        let tip = match tip_cache
            .entry(tip_key)
            .or_insert_with(|| {
                resolve_destination_tip_uncached(
                    opened,
                    &selected.default_target,
                    &selected.destination,
                )
            })
            .clone()
        {
            Ok(tip) => tip,
            Err(e) => {
                preflight.push(PreflightOutcome::Keep(e));
                continue;
            }
        };
        let is_ancestor = is_cleanup_ancestor(opened, ref_id, tip);
        let integrated = if is_ancestor {
            Ok(true)
        } else {
            if preflight_checkouts.is_none() {
                preflight_checkouts = Some(list_checkouts_for_cleanup(opened, env));
            }
            match preflight_checkouts.as_ref().unwrap() {
                Ok(entries) => check_cleanup_tree_integrated(
                    opened,
                    env,
                    ref_id,
                    tip,
                    &selected.destination,
                    entries,
                    &pass.paths,
                ),
                Err(e) => Err(e.clone()),
            }
        };
        match integrated {
            Ok(true) => preflight.push(PreflightOutcome::Eligible(EligibleBranch {
                name: cand.name,
                number: cand.number,
                ref_id,
                tip,
                is_ancestor,
                selected,
            })),
            Ok(false) => preflight.push(PreflightOutcome::Keep(format!(
                "branch is not merged into local {}",
                selected.destination
            ))),
            Err(e) => preflight.push(PreflightOutcome::Keep(e)),
        }
    }

    after_preflight();

    // Step 2: Process candidates in exact ref-name order while holding at most
    // one live task lock at a time (`task_lock` -> `metadata_lock` -> ref locks).
    // Contiguous eligible branches sharing the same task number (for example
    // `task/foo-1` and `task/foo-1-99999`) share that single task lock while
    // preparing and revalidating independent ref transactions per branch.
    let mut idx = 0;
    while idx < preflight.len() {
        match &preflight[idx] {
            PreflightOutcome::Keep(reason) => {
                emit_pass2_outcome(candidates[idx].name, &Err(reason.clone()), out, out_pres);
                idx += 1;
            }
            PreflightOutcome::Eligible(first) => {
                let task_number = first.number;
                let mut end = idx + 1;
                while end < preflight.len() {
                    if let PreflightOutcome::Eligible(next) = &preflight[end] {
                        if next.number == task_number {
                            end += 1;
                            continue;
                        }
                    }
                    break;
                }

                let group_outcomes: Vec<Result<(), String>> =
                    match acquire_task_lock(state_dir, prefix, task_number, &pass.paths) {
                        Err(e) => vec![Err(e); end - idx],
                        Ok(_task_lock) => match StateLock::acquire_with_timeout(
                            &metadata_lock_path(&opened.common_dir),
                            Duration::from_secs(30),
                        ) {
                            Err(e) => {
                                let err = e.to_string();
                                vec![Err(err); end - idx]
                            }
                            Ok(_metadata_lock) => preflight[idx..end]
                                .iter()
                                .map(|item| match item {
                                    PreflightOutcome::Eligible(cand) => {
                                        verify_and_delete_branch_with_hooks(
                                            opened,
                                            env,
                                            cand,
                                            pass,
                                            after_prepare,
                                            before_reservation_markers,
                                        )
                                    }
                                    PreflightOutcome::Keep(_) => unreachable!(),
                                })
                                .collect(),
                        },
                    };

                for (cand, outcome) in candidates[idx..end].iter().zip(group_outcomes.iter()) {
                    emit_pass2_outcome(cand.name, outcome, out, out_pres);
                }
                idx = end;
            }
        }
    }
}

/// Preview or apply cleanup of merged task worktrees (Pass 1, sorted by cleaned
/// worktree path) and branches (Pass 2, sorted by ref name). Returns the number
/// of preview removals (`0` in `--apply` mode).
#[allow(clippy::too_many_arguments)]
pub fn run_cleanup(
    cwd: &Path,
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    prefix: &str,
    task_branch_prefix: &str,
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

    let (entries, raw_worktrees) = list_checkouts_with_worktrees_for_cleanup(opened, env)?;
    let branch_prefix = format!(
        "refs/heads/{task_branch_prefix}{}-",
        prefix.to_ascii_lowercase()
    );
    let refs = references_with_prefix(opened, &branch_prefix)?;
    let matches = |n: usize| n != 0 && filter_number.is_none_or(|want| want == n);
    let branches: Vec<(String, crate::inspect::RefTarget)> = refs
        .into_iter()
        .filter(|(name, _)| {
            task_branch_number(prefix, task_branch_prefix, name).is_some_and(matches)
        })
        .collect();

    let paths = PathFormatter::for_env(cwd, env);
    let mut pass = CleanupPass::new(opened, env, cwd, apply, entries.clone());
    if !apply {
        pass.set_preview_worktrees(raw_worktrees);
        let mut candidate_numbers = BTreeSet::new();
        for entry in &entries {
            if entry.name.is_some() {
                if let Some(n) = entry
                    .head
                    .branch
                    .as_deref()
                    .and_then(|b| task_branch_number(prefix, task_branch_prefix, b))
                    .filter(|&n| matches(n))
                {
                    candidate_numbers.insert(n);
                }
            }
        }
        for (name, _) in &branches {
            if let Some(n) = task_branch_number(prefix, task_branch_prefix, name) {
                candidate_numbers.insert(n);
            }
        }
        pass.set_preview_candidate_numbers(candidate_numbers.into_iter().collect());
    }
    let mut preview_removals = 0usize;

    let mut attempt = |n: usize,
                       label: &str,
                       pass: &mut CleanupPass<'_>,
                       clean: &mut dyn FnMut(&mut CleanupPass<'_>) -> Result<(), String>|
     -> bool {
        let res = (|| -> Result<(), String> {
            let _task_lock = if apply {
                Some(acquire_task_lock(&state_dir, prefix, n, &paths)?)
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
            .and_then(|b| task_branch_number(prefix, task_branch_prefix, b))
            .unwrap_or(0);
        if !matches(n) || entry.name.is_none() {
            retained.push(entry.clone());
            continue;
        }
        let label = paths.format_path(&entry.work_dir);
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
    if apply {
        run_apply_branch_pass(
            opened,
            env,
            &state_dir,
            prefix,
            task_branch_prefix,
            &branches,
            &mut pass,
            out,
            out_pres,
        );
    } else {
        for (name, target_ref) in &branches {
            let Some(n) = task_branch_number(prefix, task_branch_prefix, name) else {
                continue;
            };
            let short = name.strip_prefix("refs/heads/").unwrap_or(name);
            let label = format!("branch {short}");
            attempt(n, &label, &mut pass, &mut |pass| {
                let selected = pass.select_destination(n)?;
                preview_merged_branch(name, target_ref, &retained, &selected, pass)
            });
        }
    }

    Ok(preview_removals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_git::run_git;
    use tempfile::TempDir;

    fn test_env(home: &Path) -> DiscoveryEnv {
        DiscoveryEnv {
            home: Some(home.to_path_buf()),
            xdg_config_home: Some(home.join(".config")),
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        }
    }

    #[test]
    fn cleanup_integrated_apply_short_circuits_ancestors_without_listing_worktrees() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);
        run_git(&repo_dir, &["branch", "ancestor"]);

        run_git(&repo_dir, &["checkout", "-b", "squash", "main"]);
        fs::write(repo_dir.join("f.txt"), "v2\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "task"]);

        run_git(&repo_dir, &["checkout", "main"]);
        fs::write(repo_dir.join("f.txt"), "v2\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "squash"]);

        let env = test_env(tmp.path());
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let dest_tip = reference_exact(&opened, "refs/heads/main")
            .unwrap()
            .id
            .unwrap();
        let ancestor = reference_exact(&opened, "refs/heads/ancestor")
            .unwrap()
            .id
            .unwrap();
        let squash = reference_exact(&opened, "refs/heads/squash")
            .unwrap()
            .id
            .unwrap();

        // Replace `.git/worktrees` with a regular file so `list_checkouts_for_cleanup`
        // fails immediately if invoked.
        let worktrees_path = opened.common_dir.join("worktrees");
        fs::write(&worktrees_path, b"not a directory").unwrap();

        let mut pass = CleanupPass::new(&opened, &env, &repo_dir, true, Vec::new());

        // Equal tip and true ancestor both short-circuit without touching worktrees.
        assert!(pass.cleanup_integrated(dest_tip, dest_tip, "main").unwrap());
        assert!(pass.cleanup_integrated(ancestor, dest_tip, "main").unwrap());

        // Non-ancestor squash commit falls through to `list_checkouts_for_cleanup`.
        let err = pass
            .cleanup_integrated(squash, dest_tip, "main")
            .unwrap_err();
        assert!(
            err.contains("list linked worktrees:") && err.contains("is not a real directory"),
            "expected list_checkouts_for_cleanup to run for non-ancestor commit, got: {err}"
        );

        // Restoring `.git/worktrees` lets the squash commit complete tree-merge simulation.
        fs::remove_file(&worktrees_path).unwrap();
        assert!(pass.cleanup_integrated(squash, dest_tip, "main").unwrap());
    }

    #[test]
    fn clean_apply_re_verifies_ticket_cleanliness_and_target_after_select_destination() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);

        let env = test_env(tmp.path());
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "UNIT", None, &sig_env, true).unwrap();
        store
            .commit_changes(
                &[
                    (
                        "UNIT-1 Worktree.md",
                        b"# UNIT-1: Worktree\n\nStatus: open\n\n## Description\n\nBody.\n",
                    ),
                    (
                        "UNIT-2 Branch.md",
                        b"# UNIT-2: Branch\n\nStatus: open\n\n## Description\n\nBody.\n",
                    ),
                ],
                &[],
                "add tickets",
                &sig_env,
            )
            .unwrap();
        let tasks_wt = store.worktree_path.clone();

        let wt1_path = fs::canonicalize(tmp.path()).unwrap().join("wt-unit-1");
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                "task/unit-1",
                wt1_path.to_str().unwrap(),
                "main",
            ],
        );
        run_git(&repo_dir, &["branch", "task/unit-2", "main"]);
        run_git(&repo_dir, &["branch", "task/unit-3", "main"]);

        let state_dir = repo_state_dir(&opened.common_dir);
        ensure_state_dir(&state_dir).unwrap();

        // 1. Worktree: select_destination succeeds, then uncommitted Topic: edit arrives
        //    before clean_merged_worktree acquires locks.
        let entries = list_checkouts_for_cleanup(&opened, &env).unwrap();
        let wt1_entry = entries
            .iter()
            .find(|e| e.head.branch.as_deref() == Some("refs/heads/task/unit-1"))
            .unwrap()
            .clone();
        let mut pass = CleanupPass::new(&opened, &env, &repo_dir, true, entries.clone());
        let selected1 = pass.select_destination(1).unwrap();
        assert_eq!(selected1.destination, "main");

        fs::write(
            tasks_wt.join("UNIT-1 Worktree.md"),
            "# UNIT-1: Worktree\n\nStatus: open\nTopic: other\n\n## Description\n\nEdited.\n",
        )
        .unwrap();
        let err = clean_merged_worktree(
            &opened, &env, &state_dir, &wt1_entry, &repo_dir, "UNIT", 1, &selected1, true,
            &mut pass,
        )
        .unwrap_err();
        assert!(
            err.contains("uncommitted changes"),
            "expected uncommitted changes error for worktree, got: {err}"
        );
        assert!(wt1_path.exists(), "worktree must not be deleted");
        run_git(&tasks_wt, &["checkout", "--", "UNIT-1 Worktree.md"]);

        // 2. Live Pass 2 branch path: batched preflight succeeds, then an
        //    uncommitted `Topic:` edit arrives before the prepared ref
        //    transaction commits.
        let selected2 = pass.select_destination(2).unwrap();
        assert_eq!(selected2.destination, "main");
        let target2 = reference_exact(&opened, "refs/heads/task/unit-2").unwrap();
        let branches2 = vec![("refs/heads/task/unit-2".to_string(), target2)];
        let mut out2 = Vec::new();
        let mut after_preflight_ran = false;
        run_apply_branch_pass_with_hooks(
            &opened,
            &env,
            &state_dir,
            "UNIT",
            "task/",
            &branches2,
            &mut pass,
            &mut out2,
            Presentation::new(false, None, None, 0),
            &mut || {
                after_preflight_ran = true;
                fs::write(
                    tasks_wt.join("UNIT-2 Branch.md"),
                    "# UNIT-2: Branch\n\nStatus: open\nTopic: other\n\n## Description\n\nEdited.\n",
                )
                .unwrap();
            },
            &mut |_| {},
            &mut |_| {},
        );
        assert!(after_preflight_ran);
        let out2_str = String::from_utf8(out2).unwrap();
        assert!(
            out2_str.contains("Keep branch task/unit-2: ")
                && out2_str.contains("uncommitted changes"),
            "expected uncommitted changes error for Pass 2 branch, got: {out2_str}"
        );
        assert!(
            reference_exact(&opened, "refs/heads/task/unit-2").is_ok(),
            "branch must not be deleted"
        );
        run_git(&tasks_wt, &["checkout", "--", "UNIT-2 Branch.md"]);

        // 3. Previously ticketless branch on the live Pass 2 path: untracked
        //    ticket with conflict markers materializes after preflight.
        let target3 = reference_exact(&opened, "refs/heads/task/unit-3").unwrap();
        let branches3 = vec![("refs/heads/task/unit-3".to_string(), target3)];
        let mut out3 = Vec::new();
        let mut after_preflight_ran = false;
        run_apply_branch_pass_with_hooks(
            &opened,
            &env,
            &state_dir,
            "UNIT",
            "task/",
            &branches3,
            &mut pass,
            &mut out3,
            Presentation::new(false, None, None, 0),
            &mut || {
                after_preflight_ran = true;
                fs::write(
                    tasks_wt.join("UNIT-3 Untracked.md"),
                    "# UNIT-3: Untracked\n\n<<<<<<< HEAD\nTopic: a\n=======\nTopic: b\n>>>>>>> branch\n",
                )
                .unwrap();
            },
            &mut |_| {},
            &mut |_| {},
        );
        assert!(after_preflight_ran);
        let out3_str = String::from_utf8(out3).unwrap();
        assert!(
            out3_str.contains("Keep branch task/unit-3: ")
                && out3_str.contains("uncommitted changes"),
            "expected uncommitted changes error for untracked ticket on Pass 2, got: {out3_str}"
        );
        assert!(
            reference_exact(&opened, "refs/heads/task/unit-3").is_ok(),
            "branch must not be deleted"
        );
        fs::remove_file(tasks_wt.join("UNIT-3 Untracked.md")).unwrap();

        // 4. Stale CleanupTarget rejected even when ticket is clean and refs/heads/tasks matches.
        let mut stale = selected2.clone();
        stale.destination = "other".to_string();
        let err = pass
            .verify_apply_metadata(2, &stale, "refs/heads/task/unit-2")
            .unwrap_err();
        assert!(
            err.contains("task destination changed from \"other\" to \"main\""),
            "expected destination mismatch error, got: {err}"
        );
        let mut stale_default = selected2;
        stale_default.default_target = "other".to_string();
        let err = pass
            .verify_apply_metadata(2, &stale_default, "refs/heads/task/unit-2")
            .unwrap_err();
        assert!(
            err.contains("task metadata changed during cleanup"),
            "expected metadata mismatch error, got: {err}"
        );
    }

    #[test]
    fn clean_merged_worktree_apply_defers_cleanliness_and_nested_repo_checks_until_locked() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join(".gitignore"), "ignored-nested/\n").unwrap();
        run_git(&repo_dir, &["add", ".gitignore"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);

        let env = test_env(tmp.path());
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        TaskStore::init(&opened, &env, "DEF", None, &sig_env, true).unwrap();

        let wt_path = fs::canonicalize(tmp.path()).unwrap().join("wt-def-1");
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                "task/def-1",
                wt_path.to_str().unwrap(),
                "main",
            ],
        );
        let dirty_file = wt_path.join("dirty.txt");
        fs::write(&dirty_file, "wip\n").unwrap();
        let nested_repo = wt_path.join("ignored-nested/sub");
        fs::create_dir_all(nested_repo.join(".git")).unwrap();

        let state_dir = repo_state_dir(&opened.common_dir);
        ensure_state_dir(&state_dir).unwrap();

        let entries = list_checkouts_for_cleanup(&opened, &env).unwrap();
        let wt_entry = entries
            .iter()
            .find(|e| e.head.branch.as_deref() == Some("refs/heads/task/def-1"))
            .unwrap()
            .clone();

        // While `merge.lock` is held, `--apply` must fail on lock acquisition without
        // running any pre-lock cleanliness or nested-repo walk.
        let merge_lock = StateLock::try_exclusive(&state_dir.join("merge.lock")).unwrap();
        let mut apply_pass = CleanupPass::new(&opened, &env, &repo_dir, true, entries.clone());
        let selected = apply_pass.select_destination(1).unwrap();
        let busy_err = clean_merged_worktree(
            &opened,
            &env,
            &state_dir,
            &wt_entry,
            &repo_dir,
            "DEF",
            1,
            &selected,
            true,
            &mut apply_pass,
        )
        .unwrap_err();
        assert!(
            !busy_err.contains("worktree is dirty") && !busy_err.contains("nested Git repository"),
            "expected --apply to fail on merge.lock before worktree audit, got: {busy_err}"
        );
        drop(merge_lock);

        // Once unlocked, preview and `--apply` emit identical diagnostics for both dirty
        // worktrees and nested `.git` repositories.
        let mut preview_pass = CleanupPass::new(&opened, &env, &repo_dir, false, entries.clone());
        let prev_dirty = clean_merged_worktree(
            &opened,
            &env,
            &state_dir,
            &wt_entry,
            &repo_dir,
            "DEF",
            1,
            &selected,
            false,
            &mut preview_pass,
        )
        .unwrap_err();
        let apply_dirty = clean_merged_worktree(
            &opened,
            &env,
            &state_dir,
            &wt_entry,
            &repo_dir,
            "DEF",
            1,
            &selected,
            true,
            &mut apply_pass,
        )
        .unwrap_err();
        assert!(
            prev_dirty.starts_with("worktree is dirty: "),
            "unexpected dirty diagnostic: {prev_dirty}"
        );
        assert_eq!(apply_dirty, prev_dirty);

        fs::remove_file(&dirty_file).unwrap();
        let prev_nested = clean_merged_worktree(
            &opened,
            &env,
            &state_dir,
            &wt_entry,
            &repo_dir,
            "DEF",
            1,
            &selected,
            false,
            &mut preview_pass,
        )
        .unwrap_err();
        let apply_nested = clean_merged_worktree(
            &opened,
            &env,
            &state_dir,
            &wt_entry,
            &repo_dir,
            "DEF",
            1,
            &selected,
            true,
            &mut apply_pass,
        )
        .unwrap_err();
        assert_eq!(
            prev_nested,
            format!("nested Git repository at {}", nested_repo.display())
        );
        assert_eq!(apply_nested, prev_nested);
        assert!(wt_path.exists());
    }

    #[test]
    fn cleanup_destinations_with_store_matches_single_task_selection_for_mixed_tickets() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);

        let env = test_env(tmp.path());
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "BAT", None, &sig_env, true).unwrap();
        store
            .commit_changes(
                &[
                    ("BAT-1 Clean.md", b"# BAT-1: Clean\n\nStatus: open\n"),
                    (
                        "archive/0/BAT-2 Archived.md",
                        b"# BAT-2: Archived\n\nStatus: done\nTopic: release\n",
                    ),
                    ("BAT-3 Dirty.md", b"# BAT-3: Dirty\n\nStatus: open\n"),
                    (
                        "BAT-4 Conflicted.md",
                        b"# BAT-4: Conflicted\n\n<<<<<<< HEAD\nTopic: a\n=======\nTopic: b\n>>>>>>> b\n",
                    ),
                    ("BAT-5 BadUtf8.md", b"\xff\xfeTopic: x\n"),
                ],
                &[],
                "seed mixed tickets",
                &sig_env,
            )
            .unwrap();
        fs::write(
            store.worktree_path.join("BAT-3 Dirty.md"),
            "# BAT-3: Dirty\n\nStatus: open\nTopic: other\n",
        )
        .unwrap();
        fs::write(
            store.worktree_path.join("BAT-6 Untracked.md"),
            "# BAT-6: Untracked\n\n<<<<<<< HEAD\nTopic: a\n=======\nTopic: b\n>>>>>>> b\n",
        )
        .unwrap();

        let nums = [1, 2, 3, 4, 5, 6, 99];
        let batched = cleanup_destinations_with_store(&store, &nums).unwrap();
        for n in nums {
            let single = cleanup_destination_with_store(&store, n);
            assert_eq!(
                batched[&n], single,
                "batched destination selection diverged from single-task selection for task {n}"
            );
        }
        assert_eq!(batched[&1].as_ref().unwrap().destination, "main");
        assert_eq!(batched[&2].as_ref().unwrap().destination, "release");
        assert!(
            batched[&3]
                .as_ref()
                .unwrap_err()
                .contains("uncommitted changes")
        );
        assert!(batched[&4].as_ref().unwrap_err().contains("conflict"));
        assert!(batched[&5].as_ref().unwrap_err().contains("UTF-8"));
        assert!(
            batched[&6]
                .as_ref()
                .unwrap_err()
                .contains("uncommitted changes")
        );
        assert_eq!(batched[&99].as_ref().unwrap().destination, "main");
    }

    #[test]
    fn pass2_apply_revalidates_mutable_state_inside_prepared_ref_transaction() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);

        let env = test_env(tmp.path());
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "TX", None, &sig_env, true).unwrap();
        store
            .commit_changes(
                &[
                    ("TX-1 Checkout.md", b"# TX-1: Checkout\n\nStatus: done\n"),
                    ("TX-2 Rebase.md", b"# TX-2: Rebase\n\nStatus: done\n"),
                    ("TX-3 Bisect.md", b"# TX-3: Bisect\n\nStatus: done\n"),
                    ("TX-4 Dirty.md", b"# TX-4: Dirty\n\nStatus: done\n"),
                    // TX-5 intentionally absent (ticketless at preflight).
                    ("TX-6 Topic.md", b"# TX-6: Topic\n\nStatus: done\n"),
                    ("TX-7 Clean.md", b"# TX-7: Clean\n\nStatus: done\n"),
                ],
                &[],
                "seed tx tickets",
                &sig_env,
            )
            .unwrap();
        let tasks_wt = store.worktree_path.clone();

        let wt_det = fs::canonicalize(tmp.path()).unwrap().join("wt-det");
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "--detach",
                wt_det.to_str().unwrap(),
                "main",
            ],
        );
        let det_gitdir = opened.common_dir.join("worktrees/wt-det");

        for n in 1..=7 {
            run_git(&repo_dir, &["branch", &format!("task/tx-{n}"), "main"]);
        }

        let state_dir = repo_state_dir(&opened.common_dir);
        ensure_state_dir(&state_dir).unwrap();
        let branches: Vec<(String, crate::inspect::RefTarget)> =
            references_with_prefix(&opened, "refs/heads/task/tx-")
                .unwrap()
                .into_iter()
                .collect();
        let mut pass = CleanupPass::new(&opened, &env, &repo_dir, true, Vec::new());
        let mut out = Vec::new();
        let mut seen_prepared: Vec<String> = Vec::new();

        run_apply_branch_pass_with_hooks(
            &opened,
            &env,
            &state_dir,
            "TX",
            "task/",
            &branches,
            &mut pass,
            &mut out,
            Presentation::new(false, None, None, 0),
            &mut || {},
            &mut |ref_name| {
                // Verify all three pinned ref locks are live on disk before
                // mutable-state revalidation runs.
                assert!(
                    opened.common_dir.join(format!("{ref_name}.lock")).exists(),
                    "expected prepared target ref lock for {ref_name}"
                );
                assert!(
                    opened.common_dir.join("refs/heads/main.lock").exists(),
                    "expected prepared destination ref lock for {ref_name}"
                );
                assert!(
                    opened.common_dir.join("refs/heads/tasks.lock").exists(),
                    "expected prepared metadata ref lock for {ref_name}"
                );
                seen_prepared.push(ref_name.to_owned());

                // Mutate non-ref state AFTER `RefTransaction::prepare` without
                // touching any pinned ref OID.
                match ref_name {
                    "refs/heads/task/tx-1" => {
                        fs::write(opened.git_dir.join("HEAD"), "ref: refs/heads/task/tx-1\n")
                            .unwrap();
                    }
                    "refs/heads/task/tx-2" => {
                        fs::create_dir_all(det_gitdir.join("rebase-merge")).unwrap();
                        fs::write(
                            det_gitdir.join("rebase-merge/head-name"),
                            "refs/heads/task/tx-2\n",
                        )
                        .unwrap();
                    }
                    "refs/heads/task/tx-3" => {
                        fs::write(det_gitdir.join("BISECT_START"), "refs/heads/task/tx-3\n")
                            .unwrap();
                    }
                    "refs/heads/task/tx-4" => {
                        fs::write(
                            tasks_wt.join("TX-4 Dirty.md"),
                            "# TX-4: Dirty\n\nStatus: done\nTopic: other\n",
                        )
                        .unwrap();
                    }
                    "refs/heads/task/tx-5" => {
                        fs::write(
                            tasks_wt.join("TX-5 New.md"),
                            "# TX-5: New\n\nStatus: open\nTopic: other\n",
                        )
                        .unwrap();
                    }
                    "refs/heads/task/tx-6" => {
                        fs::write(
                            tasks_wt.join("TX-99 Protector.md"),
                            "# TX-99: Protector\n\nStatus: open\nTopic: task/tx-6\n",
                        )
                        .unwrap();
                    }
                    "refs/heads/task/tx-7" => {}
                    other => panic!("unexpected branch: {other}"),
                }
            },
            &mut |_| {},
        );

        assert_eq!(seen_prepared.len(), 7);
        let out_str = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out_str.lines().collect();
        assert_eq!(lines.len(), 7, "unexpected output:\n{out_str}");
        assert!(
            lines[0].contains("Keep branch task/tx-1: still checked out at "),
            "got: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("Keep branch task/tx-2: rebase at ")
                && lines[1].contains("still uses the branch"),
            "got: {}",
            lines[1]
        );
        assert!(
            lines[2].contains("Keep branch task/tx-3: bisect at ")
                && lines[2].contains("still uses the branch"),
            "got: {}",
            lines[2]
        );
        assert!(
            lines[3].contains("Keep branch task/tx-4: ")
                && lines[3].contains("uncommitted changes"),
            "got: {}",
            lines[3]
        );
        assert!(
            lines[4].contains("Keep branch task/tx-5: ")
                && lines[4].contains("uncommitted changes"),
            "got: {}",
            lines[4]
        );
        assert_eq!(
            lines[5],
            "Keep branch task/tx-6: branch is the recorded destination for TX-99; retarget that task first"
        );
        assert_eq!(lines[6], "Removed branch task/tx-7");

        for kept in 1..=6 {
            let ref_name = format!("refs/heads/task/tx-{kept}");
            assert!(
                reference_exact(&opened, &ref_name).is_ok(),
                "{ref_name} must be preserved when state changes after prepare"
            );
            assert!(
                !opened.common_dir.join(format!("{ref_name}.lock")).exists(),
                "stale ref lock left behind for {ref_name}"
            );
        }
        assert!(
            reference_exact(&opened, "refs/heads/task/tx-7").is_err(),
            "untouched task/tx-7 should have been removed"
        );
        assert!(!opened.common_dir.join("refs/heads/main.lock").exists());
        assert!(!opened.common_dir.join("refs/heads/tasks.lock").exists());
    }

    #[test]
    fn pass2_apply_bounds_live_task_locks_to_one_task_at_a_time() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);

        let env = test_env(tmp.path());
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        TaskStore::init(&opened, &env, "BND", None, &sig_env, true).unwrap();

        let branch_names = [
            "task/bnd-1",
            "task/bnd-1-99999",
            "task/bnd-2",
            "task/bnd-3",
            "task/bnd-4",
            "task/bnd-5",
            "task/bnd-6",
        ];
        for branch in branch_names {
            run_git(&repo_dir, &["branch", branch, "main"]);
        }

        let state_dir = repo_state_dir(&opened.common_dir);
        ensure_state_dir(&state_dir).unwrap();
        let branches: Vec<(String, crate::inspect::RefTarget)> =
            references_with_prefix(&opened, "refs/heads/task/bnd-")
                .unwrap()
                .into_iter()
                .collect();
        let mut pass = CleanupPass::new(&opened, &env, &repo_dir, true, Vec::new());
        let mut out = Vec::new();
        let mut prepared_count = 0usize;

        run_apply_branch_pass_with_hooks(
            &opened,
            &env,
            &state_dir,
            "BND",
            "task/",
            &branches,
            &mut pass,
            &mut out,
            Presentation::new(false, None, None, 0),
            &mut || {},
            &mut |ref_name| {
                prepared_count += 1;
                let current = task_branch_number("BND", "task/", ref_name).unwrap();
                let held: Vec<usize> = (1..=6)
                    .filter(|&n| {
                        probe_lock_held(&task_lock_path(&state_dir, "BND", n)).unwrap_or(false)
                    })
                    .collect();
                assert_eq!(
                    held,
                    vec![current],
                    "expected only current task {current} lock held while processing {ref_name}, got: {held:?}"
                );
            },
            &mut |_| {},
        );

        assert_eq!(prepared_count, branch_names.len());
        for n in 1..=6 {
            assert!(
                !probe_lock_held(&task_lock_path(&state_dir, "BND", n)).unwrap_or(false),
                "task lock {n} must be released after pass 2 finishes"
            );
        }
        let out_str = String::from_utf8(out).unwrap();
        let expected: Vec<String> = branch_names
            .iter()
            .map(|b| format!("Removed branch {b}"))
            .collect();
        let actual: Vec<&str> = out_str.lines().collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn pass1_apply_revalidates_non_ancestor_policy_inside_ref_locks_with_unchanged_oids() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);

        // Create a squashed non-ancestor branch (`task/p1-1`) and an ancestor branch (`task/p1-2`).
        run_git(&repo_dir, &["checkout", "-b", "task/p1-1", "main"]);
        fs::write(repo_dir.join("f.txt"), "v2\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "task squash"]);

        run_git(&repo_dir, &["checkout", "main"]);
        fs::write(repo_dir.join("f.txt"), "v2\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "squash into main"]);
        run_git(&repo_dir, &["branch", "task/p1-2", "main"]);

        let env = test_env(tmp.path());
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        TaskStore::init(&opened, &env, "P1", None, &sig_env, true).unwrap();

        let wt_base = fs::canonicalize(tmp.path()).unwrap();
        let wt1_path = wt_base.join("wt-p1-1");
        let wt2_path = wt_base.join("wt-p1-2");
        run_git(
            &repo_dir,
            &["worktree", "add", wt1_path.to_str().unwrap(), "task/p1-1"],
        );
        run_git(
            &repo_dir,
            &["worktree", "add", wt2_path.to_str().unwrap(), "task/p1-2"],
        );

        let state_dir = repo_state_dir(&opened.common_dir);
        ensure_state_dir(&state_dir).unwrap();
        let entries = list_checkouts_for_cleanup(&opened, &env).unwrap();
        let wt1_entry = entries
            .iter()
            .find(|e| e.head.branch.as_deref() == Some("refs/heads/task/p1-1"))
            .unwrap()
            .clone();
        let wt2_entry = entries
            .iter()
            .find(|e| e.head.branch.as_deref() == Some("refs/heads/task/p1-2"))
            .unwrap()
            .clone();

        let branch1_oid = reference_exact(&opened, "refs/heads/task/p1-1")
            .unwrap()
            .id
            .unwrap();
        let main_oid = reference_exact(&opened, "refs/heads/main")
            .unwrap()
            .id
            .unwrap();
        let tasks_oid = reference_exact(&opened, STORE_BRANCH).unwrap().id.unwrap();

        let mut pass = CleanupPass::new(&opened, &env, &repo_dir, true, entries.clone());
        let selected1 = pass.select_destination(1).unwrap();

        // 1. Uncommitted `.gitattributes` added to checked-out destination inside ref locks.
        let mut hook_ran = false;
        let err = clean_merged_worktree_with_hook(
            &opened,
            &env,
            &state_dir,
            &wt1_entry,
            &repo_dir,
            "P1",
            1,
            &selected1,
            true,
            &mut pass,
            &mut || {
                hook_ran = true;
                assert!(opened.common_dir.join("refs/heads/task/p1-1.lock").exists());
                assert!(opened.common_dir.join("refs/heads/main.lock").exists());
                assert!(opened.common_dir.join("refs/heads/tasks.lock").exists());
                fs::write(repo_dir.join(".gitattributes"), "f.txt merge=custom\n").unwrap();
            },
        )
        .unwrap_err();
        assert!(hook_ran);
        assert!(
            err.contains("unsupported cleanup merge attribute at 'f.txt'"),
            "expected attribute rejection inside ref locks, got: {err}"
        );
        assert!(wt1_path.exists(), "worktree must be preserved");
        assert!(!opened.common_dir.join("refs/heads/task/p1-1.lock").exists());
        assert!(!opened.common_dir.join("refs/heads/main.lock").exists());
        assert!(!opened.common_dir.join("refs/heads/tasks.lock").exists());
        fs::remove_file(repo_dir.join(".gitattributes")).unwrap();

        // 2. Staged-only `.gitattributes` in destination index (removed from working tree).
        let mut hook_ran = false;
        let err = clean_merged_worktree_with_hook(
            &opened,
            &env,
            &state_dir,
            &wt1_entry,
            &repo_dir,
            "P1",
            1,
            &selected1,
            true,
            &mut pass,
            &mut || {
                hook_ran = true;
                fs::write(repo_dir.join(".gitattributes"), "f.txt merge=custom\n").unwrap();
                run_git(&repo_dir, &["add", ".gitattributes"]);
                fs::remove_file(repo_dir.join(".gitattributes")).unwrap();
            },
        )
        .unwrap_err();
        assert!(hook_ran);
        assert!(
            err.contains("unsupported cleanup merge attribute at 'f.txt'"),
            "expected staged index attribute rejection inside ref locks, got: {err}"
        );
        assert!(wt1_path.exists(), "worktree must be preserved");
        run_git(&repo_dir, &["rm", "--cached", ".gitattributes"]);

        // 3. Repository merge config policy changed inside ref locks without touching refs.
        let mut hook_ran = false;
        let err = clean_merged_worktree_with_hook(
            &opened,
            &env,
            &state_dir,
            &wt1_entry,
            &repo_dir,
            "P1",
            1,
            &selected1,
            true,
            &mut pass,
            &mut || {
                hook_ran = true;
                run_git(
                    &repo_dir,
                    &["config", "branch.main.mergeoptions", "--no-ff"],
                );
            },
        )
        .unwrap_err();
        assert!(hook_ran);
        assert!(
            err.contains("unsupported cleanup merge policy: branch.main.mergeoptions"),
            "expected config policy rejection inside ref locks, got: {err}"
        );
        assert!(wt1_path.exists(), "worktree must be preserved");

        // All three pinned ref OIDs remained completely unchanged throughout.
        assert_eq!(
            reference_exact(&opened, "refs/heads/task/p1-1").unwrap().id,
            Some(branch1_oid)
        );
        assert_eq!(
            reference_exact(&opened, "refs/heads/main").unwrap().id,
            Some(main_oid)
        );
        assert_eq!(
            reference_exact(&opened, STORE_BRANCH).unwrap().id,
            Some(tasks_oid)
        );

        // 4. Ancestry shortcut still succeeds even while `branch.main.mergeoptions` is active.
        let selected2 = pass.select_destination(2).unwrap();
        clean_merged_worktree_with_hook(
            &opened,
            &env,
            &state_dir,
            &wt2_entry,
            &repo_dir,
            "P1",
            2,
            &selected2,
            true,
            &mut pass,
            &mut || {},
        )
        .unwrap();
        assert!(
            !wt2_path.exists(),
            "ancestor worktree should still be removed via ancestry shortcut"
        );
    }

    #[test]
    fn pass1_apply_revalidates_unchecked_out_destination_checkout_and_config_inside_ref_locks() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);

        run_git(&repo_dir, &["checkout", "-b", "topic", "main"]);
        run_git(&repo_dir, &["checkout", "-b", "task/p1t-1", "topic"]);
        fs::write(repo_dir.join("f.txt"), "v2\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "task squash"]);

        run_git(&repo_dir, &["checkout", "topic"]);
        fs::write(repo_dir.join("f.txt"), "v2\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "squash into topic"]);
        // Leave `topic` unchecked out in any worktree.
        run_git(&repo_dir, &["checkout", "main"]);

        let env = test_env(tmp.path());
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "P1T", None, &sig_env, true).unwrap();
        store
            .commit_changes(
                &[(
                    "P1T-1 Topic.md",
                    b"# P1T-1: Topic\n\nStatus: done\nTopic: topic\n",
                )],
                &[],
                "add topic task",
                &sig_env,
            )
            .unwrap();

        let wt_base = fs::canonicalize(tmp.path()).unwrap();
        let wt1_path = wt_base.join("wt-p1t-1");
        let wt_det_path = wt_base.join("wt-p1t-det");
        run_git(
            &repo_dir,
            &["worktree", "add", wt1_path.to_str().unwrap(), "task/p1t-1"],
        );
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "--detach",
                wt_det_path.to_str().unwrap(),
                "topic",
            ],
        );
        let det_gitdir = opened.common_dir.join("worktrees/wt-p1t-det");

        let state_dir = repo_state_dir(&opened.common_dir);
        ensure_state_dir(&state_dir).unwrap();
        let entries = list_checkouts_for_cleanup(&opened, &env).unwrap();
        let wt1_entry = entries
            .iter()
            .find(|e| e.head.branch.as_deref() == Some("refs/heads/task/p1t-1"))
            .unwrap()
            .clone();

        let branch_oid = reference_exact(&opened, "refs/heads/task/p1t-1")
            .unwrap()
            .id
            .unwrap();
        let topic_oid = reference_exact(&opened, "refs/heads/topic")
            .unwrap()
            .id
            .unwrap();
        let tasks_oid = reference_exact(&opened, STORE_BRANCH).unwrap().id.unwrap();

        let mut pass = CleanupPass::new(&opened, &env, &repo_dir, true, entries);
        let selected = pass.select_destination(1).unwrap();
        assert_eq!(selected.destination, "topic");

        // 1. Unchecked-out destination gets `branch.topic.mergeoptions` after ref locks.
        let err = clean_merged_worktree_with_hook(
            &opened,
            &env,
            &state_dir,
            &wt1_entry,
            &repo_dir,
            "P1T",
            1,
            &selected,
            true,
            &mut pass,
            &mut || {
                assert!(opened.common_dir.join("refs/heads/topic.lock").exists());
                run_git(
                    &repo_dir,
                    &["config", "branch.topic.mergeoptions", "--no-ff"],
                );
            },
        )
        .unwrap_err();
        assert!(
            err.contains("unsupported cleanup merge policy: branch.topic.mergeoptions"),
            "expected topic policy rejection, got: {err}"
        );
        assert!(wt1_path.exists());
        run_git(
            &repo_dir,
            &["config", "--unset", "branch.topic.mergeoptions"],
        );

        // 2. Unchecked-out destination becomes checked out in `wt_det_path` with an
        //    uncommitted `.gitattributes` policy after ref locks.
        let err = clean_merged_worktree_with_hook(
            &opened,
            &env,
            &state_dir,
            &wt1_entry,
            &repo_dir,
            "P1T",
            1,
            &selected,
            true,
            &mut pass,
            &mut || {
                fs::write(det_gitdir.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
                fs::write(wt_det_path.join(".gitattributes"), "f.txt merge=custom\n").unwrap();
            },
        )
        .unwrap_err();
        assert!(
            err.contains("unsupported cleanup merge attribute at 'f.txt'"),
            "expected newly checked-out destination attribute rejection, got: {err}"
        );
        assert!(wt1_path.exists());

        assert_eq!(
            reference_exact(&opened, "refs/heads/task/p1t-1")
                .unwrap()
                .id,
            Some(branch_oid)
        );
        assert_eq!(
            reference_exact(&opened, "refs/heads/topic").unwrap().id,
            Some(topic_oid)
        );
        assert_eq!(
            reference_exact(&opened, STORE_BRANCH).unwrap().id,
            Some(tasks_oid)
        );
    }

    #[test]
    fn pass2_apply_revalidates_non_ancestor_policy_inside_prepared_ref_transaction() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);

        // Build squashed non-ancestor commits on `main` (tasks 1, 2, 3, 7) and on
        // unchecked-out `topic` (tasks 4, 5), plus an ancestor branch on `main` (task 6).
        run_git(&repo_dir, &["branch", "topic", "main"]);
        run_git(&repo_dir, &["checkout", "-b", "squash-main", "main"]);
        fs::write(repo_dir.join("f.txt"), "v2\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "squash-main"]);

        run_git(&repo_dir, &["checkout", "main"]);
        fs::write(repo_dir.join("f.txt"), "v2\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "main v2"]);

        run_git(&repo_dir, &["checkout", "-b", "squash-topic", "topic"]);
        fs::write(repo_dir.join("f.txt"), "v3\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "squash-topic"]);

        run_git(&repo_dir, &["checkout", "topic"]);
        fs::write(repo_dir.join("f.txt"), "v3\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "topic v3"]);
        run_git(&repo_dir, &["checkout", "main"]);

        for n in [1, 2, 3, 7] {
            run_git(
                &repo_dir,
                &["branch", &format!("task/p2-{n}"), "squash-main"],
            );
        }
        for n in [4, 5] {
            run_git(
                &repo_dir,
                &["branch", &format!("task/p2-{n}"), "squash-topic"],
            );
        }
        run_git(&repo_dir, &["branch", "task/p2-6", "main"]);

        let env = test_env(tmp.path());
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "P2", None, &sig_env, true).unwrap();
        store
            .commit_changes(
                &[
                    ("P2-1 WtAttr.md", b"# P2-1: WtAttr\n\nStatus: done\n"),
                    ("P2-2 IdxAttr.md", b"# P2-2: IdxAttr\n\nStatus: done\n"),
                    ("P2-3 Config.md", b"# P2-3: Config\n\nStatus: done\n"),
                    (
                        "P2-4 InfoAttr.md",
                        b"# P2-4: InfoAttr\n\nStatus: done\nTopic: topic\n",
                    ),
                    (
                        "P2-5 Checkout.md",
                        b"# P2-5: Checkout\n\nStatus: done\nTopic: topic\n",
                    ),
                    ("P2-6 Ancestor.md", b"# P2-6: Ancestor\n\nStatus: done\n"),
                    ("P2-7 Clean.md", b"# P2-7: Clean\n\nStatus: done\n"),
                ],
                &[],
                "seed p2 tickets",
                &sig_env,
            )
            .unwrap();

        let wt_base = fs::canonicalize(tmp.path()).unwrap();
        let wt_topic_path = wt_base.join("wt-p2-topic");
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "--detach",
                wt_topic_path.to_str().unwrap(),
                "topic",
            ],
        );
        let wt_topic_gitdir = opened.common_dir.join("worktrees/wt-p2-topic");
        let topic_oid = reference_exact(&opened, "refs/heads/topic")
            .unwrap()
            .id
            .unwrap();
        let main_oid = reference_exact(&opened, "refs/heads/main")
            .unwrap()
            .id
            .unwrap();
        let tasks_oid = reference_exact(&opened, STORE_BRANCH).unwrap().id.unwrap();
        let initial_oids: HashMap<usize, gix::ObjectId> = (1..=5)
            .map(|n| {
                let id = reference_exact(&opened, &format!("refs/heads/task/p2-{n}"))
                    .unwrap()
                    .id
                    .unwrap();
                (n, id)
            })
            .collect();

        let state_dir = repo_state_dir(&opened.common_dir);
        ensure_state_dir(&state_dir).unwrap();
        let branches: Vec<(String, crate::inspect::RefTarget)> =
            references_with_prefix(&opened, "refs/heads/task/p2-")
                .unwrap()
                .into_iter()
                .collect();
        let mut pass = CleanupPass::new(&opened, &env, &repo_dir, true, Vec::new());
        let mut out = Vec::new();
        let info_attrs = opened.common_dir.join("info/attributes");
        let mut prepared = Vec::new();

        run_apply_branch_pass_with_hooks(
            &opened,
            &env,
            &state_dir,
            "P2",
            "task/",
            &branches,
            &mut pass,
            &mut out,
            Presentation::new(false, None, None, 0),
            &mut || {},
            &mut |ref_name| {
                let current = task_branch_number("P2", "task/", ref_name).unwrap();
                let held: Vec<usize> = (1..=7)
                    .filter(|&n| {
                        probe_lock_held(&task_lock_path(&state_dir, "P2", n)).unwrap_or(false)
                    })
                    .collect();
                assert_eq!(held, vec![current], "expected single live task lock");
                assert!(opened.common_dir.join(format!("{ref_name}.lock")).exists());
                assert!(opened.common_dir.join("refs/heads/tasks.lock").exists());
                prepared.push(ref_name.to_owned());

                match ref_name {
                    "refs/heads/task/p2-1" => {
                        assert!(opened.common_dir.join("refs/heads/main.lock").exists());
                        fs::write(repo_dir.join(".gitattributes"), "f.txt merge=custom\n").unwrap();
                    }
                    "refs/heads/task/p2-2" => {
                        assert!(opened.common_dir.join("refs/heads/main.lock").exists());
                        // Stage `.gitattributes` into the destination index and remove the
                        // working-tree file so only the index carries the attribute.
                        run_git(&repo_dir, &["add", ".gitattributes"]);
                        fs::remove_file(repo_dir.join(".gitattributes")).unwrap();
                    }
                    "refs/heads/task/p2-3" => {
                        assert!(opened.common_dir.join("refs/heads/main.lock").exists());
                        run_git(&repo_dir, &["rm", "--cached", ".gitattributes"]);
                        run_git(
                            &repo_dir,
                            &["config", "branch.main.mergeoptions", "--no-ff"],
                        );
                    }
                    "refs/heads/task/p2-4" => {
                        assert!(opened.common_dir.join("refs/heads/topic.lock").exists());
                        fs::create_dir_all(info_attrs.parent().unwrap()).unwrap();
                        fs::write(&info_attrs, "f.txt merge=custom\n").unwrap();
                    }
                    "refs/heads/task/p2-5" => {
                        assert!(opened.common_dir.join("refs/heads/topic.lock").exists());
                        fs::remove_file(&info_attrs).unwrap();
                        fs::write(wt_topic_gitdir.join("HEAD"), "ref: refs/heads/topic\n").unwrap();
                        fs::write(wt_topic_path.join(".gitattributes"), "f.txt merge=custom\n")
                            .unwrap();
                    }
                    "refs/heads/task/p2-6" => {
                        // Ancestor branch: `branch.main.mergeoptions` is STILL set,
                        // verifying the ancestry shortcut does not re-simulate.
                        assert!(opened.common_dir.join("refs/heads/main.lock").exists());
                    }
                    "refs/heads/task/p2-7" => {
                        // Clear policy before the final clean non-ancestor branch.
                        run_git(
                            &repo_dir,
                            &["config", "--unset", "branch.main.mergeoptions"],
                        );
                    }
                    other => panic!("unexpected branch: {other}"),
                }
            },
            &mut |_| {},
        );

        assert_eq!(prepared.len(), 7);
        let out_str = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out_str.lines().collect();
        assert_eq!(lines.len(), 7, "unexpected output:\n{out_str}");
        assert!(
            lines[0].contains("Keep branch task/p2-1: ")
                && lines[0].contains("unsupported cleanup merge attribute at 'f.txt'"),
            "got: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("Keep branch task/p2-2: ")
                && lines[1].contains("unsupported cleanup merge attribute at 'f.txt'"),
            "got: {}",
            lines[1]
        );
        assert!(
            lines[2].contains("Keep branch task/p2-3: ")
                && lines[2].contains("unsupported cleanup merge policy: branch.main.mergeoptions"),
            "got: {}",
            lines[2]
        );
        assert!(
            lines[3].contains("Keep branch task/p2-4: ")
                && lines[3].contains("unsupported cleanup merge attribute at 'f.txt'"),
            "got: {}",
            lines[3]
        );
        assert!(
            lines[4].contains("Keep branch task/p2-5: ")
                && lines[4].contains("unsupported cleanup merge attribute at 'f.txt'"),
            "got: {}",
            lines[4]
        );
        assert_eq!(lines[5], "Removed branch task/p2-6");
        assert_eq!(lines[6], "Removed branch task/p2-7");

        for n in 1..=5 {
            let ref_name = format!("refs/heads/task/p2-{n}");
            assert_eq!(
                reference_exact(&opened, &ref_name).unwrap().id,
                Some(initial_oids[&n]),
                "{ref_name} must remain at its pinned OID"
            );
            assert!(
                !opened.common_dir.join(format!("{ref_name}.lock")).exists(),
                "stale ref lock left behind for {ref_name}"
            );
        }
        assert!(reference_exact(&opened, "refs/heads/task/p2-6").is_err());
        assert!(reference_exact(&opened, "refs/heads/task/p2-7").is_err());
        assert_eq!(
            reference_exact(&opened, "refs/heads/main").unwrap().id,
            Some(main_oid)
        );
        assert_eq!(
            reference_exact(&opened, "refs/heads/topic").unwrap().id,
            Some(topic_oid)
        );
        assert_eq!(
            reference_exact(&opened, STORE_BRANCH).unwrap().id,
            Some(tasks_oid)
        );
        assert!(!opened.common_dir.join("refs/heads/main.lock").exists());
        assert!(!opened.common_dir.join("refs/heads/topic.lock").exists());
        assert!(!opened.common_dir.join("refs/heads/tasks.lock").exists());
    }

    #[test]
    fn pass2_apply_rejects_inconsistent_head_and_operation_state_reservations() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("f.txt"), "v1\n").unwrap();
        run_git(&repo_dir, &["add", "f.txt"]);
        run_git(&repo_dir, &["commit", "-m", "c1"]);

        let env = test_env(tmp.path());
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        TaskStore::init(&opened, &env, "INC", None, &sig_env, true).unwrap();

        let main_oid = reference_exact(&opened, "refs/heads/main")
            .unwrap()
            .id
            .unwrap();
        let wt_det = fs::canonicalize(tmp.path()).unwrap().join("wt-inc-det");
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "--detach",
                wt_det.to_str().unwrap(),
                "main",
            ],
        );
        let det_gitdir = opened.common_dir.join("worktrees/wt-inc-det");

        for n in 1..=7 {
            run_git(&repo_dir, &["branch", &format!("task/inc-{n}"), "main"]);
        }

        let state_dir = repo_state_dir(&opened.common_dir);
        ensure_state_dir(&state_dir).unwrap();
        let branches: Vec<(String, crate::inspect::RefTarget)> =
            references_with_prefix(&opened, "refs/heads/task/inc-")
                .unwrap()
                .into_iter()
                .collect();
        let mut pass = CleanupPass::new(&opened, &env, &repo_dir, true, Vec::new());
        let mut out = Vec::new();
        let mut marker_hook_seen = Vec::new();

        run_apply_branch_pass_with_hooks(
            &opened,
            &env,
            &state_dir,
            "INC",
            "task/",
            &branches,
            &mut pass,
            &mut out,
            Presentation::new(false, None, None, 0),
            &mut || {},
            &mut |ref_name| {
                // Set up the starting HEAD + operation marker state BEFORE the final
                // `list_checkouts_for_cleanup` reads HEAD inside the prepared transaction.
                let _ = fs::remove_dir_all(det_gitdir.join("rebase-merge"));
                let _ = fs::remove_dir_all(det_gitdir.join("rebase-apply"));
                let _ = fs::remove_file(det_gitdir.join("BISECT_START"));
                fs::write(det_gitdir.join("HEAD"), format!("{main_oid}\n")).unwrap();

                match ref_name {
                    "refs/heads/task/inc-1" | "refs/heads/task/inc-4" | "refs/heads/task/inc-5" => {
                        fs::create_dir_all(det_gitdir.join("rebase-merge")).unwrap();
                        fs::write(
                            det_gitdir.join("rebase-merge/head-name"),
                            format!("{ref_name}\n"),
                        )
                        .unwrap();
                    }
                    "refs/heads/task/inc-2" => {
                        fs::create_dir_all(det_gitdir.join("rebase-apply")).unwrap();
                        fs::write(
                            det_gitdir.join("rebase-apply/head-name"),
                            format!("{ref_name}\n"),
                        )
                        .unwrap();
                    }
                    "refs/heads/task/inc-3" => {
                        fs::write(det_gitdir.join("BISECT_START"), "task/inc-3\n").unwrap();
                    }
                    "refs/heads/task/inc-6" => {
                        fs::write(det_gitdir.join("BISECT_START"), "refs/heads/task/inc-6\n")
                            .unwrap();
                    }
                    "refs/heads/task/inc-7" => {}
                    other => panic!("unexpected branch: {other}"),
                }
            },
            &mut |ref_name| {
                // Runs AFTER `fresh = list_checkouts_for_cleanup` read detached HEAD and
                // BEFORE `check_branch_reservations` reads operation markers.
                marker_hook_seen.push(ref_name.to_owned());
                match ref_name {
                    "refs/heads/task/inc-1" => {
                        // Rebase-merge finishes between HEAD read and marker read:
                        // reservation moves from `rebase-merge/head-name` to `HEAD`.
                        fs::write(det_gitdir.join("HEAD"), "ref: refs/heads/task/inc-1\n").unwrap();
                        fs::remove_dir_all(det_gitdir.join("rebase-merge")).unwrap();
                    }
                    "refs/heads/task/inc-2" => {
                        // Rebase-apply finishes between HEAD read and marker read.
                        fs::write(det_gitdir.join("HEAD"), "ref: refs/heads/task/inc-2\n").unwrap();
                        fs::remove_dir_all(det_gitdir.join("rebase-apply")).unwrap();
                    }
                    "refs/heads/task/inc-3" => {
                        // Bisect resets between HEAD read and marker read:
                        // reservation moves from `BISECT_START` to `HEAD`.
                        fs::write(det_gitdir.join("HEAD"), "ref: refs/heads/task/inc-3\n").unwrap();
                        fs::remove_file(det_gitdir.join("BISECT_START")).unwrap();
                    }
                    "refs/heads/task/inc-4" => {
                        // Marker disappears and HEAD moves to an unrelated branch so
                        // neither snapshot alone names `task/inc-4`.
                        fs::write(det_gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
                        fs::remove_dir_all(det_gitdir.join("rebase-merge")).unwrap();
                    }
                    // Steady-state rebase, steady-state bisect, and clean unreserved branch.
                    "refs/heads/task/inc-5" | "refs/heads/task/inc-6" | "refs/heads/task/inc-7" => {
                    }
                    other => panic!("unexpected branch: {other}"),
                }
            },
        );

        assert_eq!(marker_hook_seen.len(), 7);
        let out_str = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out_str.lines().collect();
        assert_eq!(lines.len(), 7, "unexpected output:\n{out_str}");
        for (idx, line) in lines.iter().enumerate().take(4) {
            let n = idx + 1;
            assert_eq!(
                *line,
                format!(
                    "Keep branch task/inc-{n}: worktree HEAD or registration changed during branch reservation check; retry"
                ),
                "inconsistent HEAD/operation-state observation must be rejected for task/inc-{n}"
            );
        }
        assert!(
            lines[4].contains("Keep branch task/inc-5: rebase at ")
                && lines[4].contains("still uses the branch"),
            "steady-state rebase handling must be preserved, got: {}",
            lines[4]
        );
        assert!(
            lines[5].contains("Keep branch task/inc-6: bisect at ")
                && lines[5].contains("still uses the branch"),
            "steady-state bisect handling must be preserved, got: {}",
            lines[5]
        );
        assert_eq!(lines[6], "Removed branch task/inc-7");

        for kept in 1..=6 {
            let ref_name = format!("refs/heads/task/inc-{kept}");
            assert!(
                reference_exact(&opened, &ref_name).is_ok(),
                "{ref_name} must be preserved"
            );
            assert!(
                !opened.common_dir.join(format!("{ref_name}.lock")).exists(),
                "stale ref lock left behind for {ref_name}"
            );
        }
        assert!(reference_exact(&opened, "refs/heads/task/inc-7").is_err());
        assert!(!opened.common_dir.join("refs/heads/main.lock").exists());
        assert!(!opened.common_dir.join("refs/heads/tasks.lock").exists());
    }
}
