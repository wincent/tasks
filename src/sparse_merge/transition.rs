use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::filter::plumbing as gix_filter;
use gix::index::entry::{Flags, Mode, Stat};
use gix::objs::tree::EntryKind;
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::OpenedRepository;
use crate::safe_fs::{
    DirCleanliness, SafeFsError, WorktreeEntryKind, check_no_symlinked_parents,
    ensure_worktree_empty_dir, inspect_worktree_entry, remove_worktree_empty_dir,
    remove_worktree_empty_dir_tree, remove_worktree_entry, write_worktree_file,
    write_worktree_symlink,
};
use crate::transactions::validate_index_format_file;
use crate::worktrees::{
    ExternalFilterDirection, configured_external_filters, matched_external_filter,
    safe_filter_options_from_records,
};

#[cfg(test)]
use super::tree::TreeLookupStats;
use super::tree::{TreeLookupCache, check_staged_vs_baseline, diff_tree_entries};
use super::{
    SparseMergeError, SparsePolicy, TreeDiffEntry, TreeEntry, index_has_conflicts, last_bool,
    protect_options_from_records, read_sparse_policy, validate_path_components,
};

/// Sparse-aware clean checkout between two trees (also exercised by sparse transition tests).
pub fn sparse_checkout_trees(
    opened: &OpenedRepository,
    base_tree_id: gix::ObjectId,
    target_tree_id: gix::ObjectId,
) -> Result<(), SparseMergeError> {
    let workdir = opened
        .work_dir
        .as_deref()
        .ok_or_else(|| SparseMergeError::Other("checkout requires a worktree".to_string()))?;
    validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())
        .map_err(SparseMergeError::Other)?;
    let current_index = opened
        .repo
        .open_index()
        .map_err(|e| SparseMergeError::Other(format!("open index: {e}")))?;
    if index_has_conflicts(&current_index) {
        return Err(SparseMergeError::Other(
            "checkout requires an index without conflicts".to_string(),
        ));
    }

    let plan = plan_sparse_transition(
        opened,
        &opened.repo,
        workdir,
        base_tree_id,
        target_tree_id,
        &current_index,
        false,
    )?;
    apply_sparse_plan(opened, workdir, &current_index, &plan)
}

#[derive(Debug)]
struct SparseUpdate {
    path: BString,
    omitted: bool,
    next: Option<TreeEntry>,
    current: Option<TreeEntry>,
}

pub(super) struct SparsePlan {
    updates: Vec<SparseUpdate>,
    /// Indices into `updates` requiring a worktree deletion or write.
    selected: Vec<usize>,
    /// Indices into `updates` where a clean directory must be cleared before writing.
    replace_dirs: Vec<usize>,
    /// Minimal synthetic index holding only `.gitattributes` entries from ancestor
    /// directories of selected regular files in the target tree.
    after_attr_index: gix::index::State,
    /// Whether at least one selected regular file will be materialized to disk.
    has_regular_writes: bool,
    #[cfg(test)]
    pub(super) lookup_stats: TreeLookupStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreePathState {
    Absent,
    Present,
    CleanDirToReplace,
}

/// Iterate the union of already-sorted `current_index` (unconflicted entries)
/// and already-sorted `tree_diff` in exact byte-lexicographical path order.
fn for_each_merged_index_and_diff<F>(
    current_index: &gix::index::State,
    tree_diff: &BTreeMap<BString, TreeDiffEntry>,
    mut f: F,
) -> Result<(), SparseMergeError>
where
    F: FnMut(
        &BStr,
        Option<&gix::index::Entry>,
        Option<TreeDiffEntry>,
    ) -> Result<(), SparseMergeError>,
{
    let cur_entries = current_index.entries();
    let mut cur_idx = 0usize;
    let mut diff_iter = tree_diff.iter().peekable();

    loop {
        while cur_idx < cur_entries.len()
            && cur_entries[cur_idx].stage() != gix::index::entry::Stage::Unconflicted
        {
            cur_idx += 1;
        }
        match (cur_entries.get(cur_idx), diff_iter.peek()) {
            (Some(c), Some((d_path, d_entry))) => {
                let c_path = c.path(current_index);
                match c_path.cmp(d_path.as_bstr()) {
                    Ordering::Less => {
                        f(c_path, Some(c), None)?;
                        cur_idx += 1;
                    }
                    Ordering::Equal => {
                        let d = **d_entry;
                        f(c_path, Some(c), Some(d))?;
                        cur_idx += 1;
                        diff_iter.next();
                    }
                    Ordering::Greater => {
                        let (path, d) = (d_path.as_bstr(), **d_entry);
                        f(path, None, Some(d))?;
                        diff_iter.next();
                    }
                }
            }
            (Some(c), None) => {
                f(c.path(current_index), Some(c), None)?;
                cur_idx += 1;
            }
            (None, Some((d_path, d_entry))) => {
                let (path, d) = (d_path.as_bstr(), **d_entry);
                f(path, None, Some(d))?;
                diff_iter.next();
            }
            (None, None) => break,
        }
    }
    Ok(())
}

/// Lazily resolves case-only rename aliases on case-insensitive filesystems
/// without eagerly cloning the full index into a lowercase map.
struct CaseRenameLookup<'a, 'repo> {
    updates: &'a [SparseUpdate],
    current_index: &'a gix::index::State,
    tree_diff: &'a BTreeMap<BString, TreeDiffEntry>,
    after_tree_cache: &'a mut TreeLookupCache<'repo>,
    is_merge: bool,
    deleted_by_lower: Option<HashMap<String, Vec<(BString, TreeEntry)>>>,
}

impl<'a, 'repo> CaseRenameLookup<'a, 'repo> {
    fn new(
        updates: &'a [SparseUpdate],
        current_index: &'a gix::index::State,
        tree_diff: &'a BTreeMap<BString, TreeDiffEntry>,
        after_tree_cache: &'a mut TreeLookupCache<'repo>,
        is_merge: bool,
    ) -> Self {
        Self {
            updates,
            current_index,
            tree_diff,
            after_tree_cache,
            is_merge,
            deleted_by_lower: None,
        }
    }

    fn find_inode_alias(
        &mut self,
        workdir: &Path,
        path: &BStr,
        dev: u64,
        ino: u64,
        scheduled_deletes: &HashSet<&[u8]>,
    ) -> Result<Option<(BString, TreeEntry)>, SparseMergeError> {
        let lower = path.to_str_lossy().to_lowercase();
        let deleted_by_lower = self.deleted_by_lower.get_or_insert_with(|| {
            let mut map: HashMap<String, Vec<(BString, TreeEntry)>> = HashMap::new();
            for u in self.updates {
                if u.next.is_none() {
                    if let Some(cur) = u.current {
                        map.entry(u.path.to_str_lossy().to_lowercase())
                            .or_default()
                            .push((u.path.clone(), cur));
                    }
                }
            }
            map
        });
        if let Some(cands) = deleted_by_lower.get(&lower) {
            for (cand_path, cand_entry) in cands {
                if cand_path.as_bstr() == path {
                    continue;
                }
                if let Ok(Some(cand_leaf)) =
                    inspect_worktree_entry(workdir, cand_path.as_bytes(), scheduled_deletes)
                {
                    let cand_stat = cand_leaf.stat();
                    if cand_stat.dev == dev && cand_stat.ino == ino {
                        return Ok(Some((cand_path.clone(), *cand_entry)));
                    }
                }
            }
        }
        // For non-merge checkouts, a path present in `current_index` but absent
        // from both `before` and `after` (staged addition) won't appear in
        // `updates`. Check `current_index` only on this rare fallback path.
        if !self.is_merge {
            for entry in self.current_index.entries() {
                if entry.stage() != gix::index::entry::Stage::Unconflicted {
                    continue;
                }
                let cand_path = entry.path(self.current_index);
                if cand_path == path || self.tree_diff.contains_key(cand_path) {
                    continue;
                }
                if cand_path.to_str_lossy().to_lowercase() != lower {
                    continue;
                }
                if self.after_tree_cache.lookup_leaf(cand_path)?.is_some() {
                    continue;
                }
                if let Ok(Some(cand_leaf)) =
                    inspect_worktree_entry(workdir, cand_path.as_bytes(), scheduled_deletes)
                {
                    let cand_stat = cand_leaf.stat();
                    if cand_stat.dev == dev && cand_stat.ino == ino {
                        return Ok(Some((
                            cand_path.to_owned(),
                            TreeEntry {
                                id: entry.id,
                                mode: entry.mode,
                            },
                        )));
                    }
                }
            }
        }
        Ok(None)
    }
}

struct CleanCheckCtx<'a, 'repo> {
    eval_repo: &'repo gix::Repository,
    workdir: &'a Path,
    filemode: bool,
    symlinks: bool,
    scheduled_deletes: &'a HashSet<&'a [u8]>,
    case_renames: CaseRenameLookup<'a, 'repo>,
    external_filters: &'a HashMap<String, HashSet<String>>,
    current_index: &'a gix::index::State,
    attr_stack: Option<gix::worktree::Stack>,
    pipeline: &'a mut gix_filter::Pipeline,
}

/// Pass 1 (in-memory only) when sparse-checkout is disabled: `omitted == was_omitted`
/// for every unchanged path, so only paths changed by `tree_diff` need inspection.
fn collect_updates_without_sparse(
    current_index: &gix::index::State,
    tree_diff: &BTreeMap<BString, TreeDiffEntry>,
    protect: gix::validate::path::component::Options,
) -> Result<Vec<SparseUpdate>, SparseMergeError> {
    let mut updates = Vec::new();
    for (path, d) in tree_diff {
        let cur = current_index
            .entry_by_path(path.as_bstr())
            .filter(|e| e.stage() == gix::index::entry::Stage::Unconflicted);
        let cur_snap = cur.map(|c| TreeEntry {
            id: c.id,
            mode: c.mode,
        });
        let omitted = cur.is_some_and(|e| e.flags.contains(Flags::SKIP_WORKTREE));

        validate_path_components(
            path.as_bstr(),
            d.after.or(d.before).map(|e| e.mode),
            protect,
        )?;

        if d.before != cur_snap && d.after != cur_snap {
            return Err(SparseMergeError::StagedConflict(
                path.to_str_lossy().into_owned(),
            ));
        }

        updates.push(SparseUpdate {
            path: path.clone(),
            omitted,
            next: d.after,
            current: cur_snap,
        });
    }
    Ok(updates)
}

/// Pass 1 (in-memory only) when sparse-checkout is enabled: evaluate sparse
/// patterns over the sorted union of `current_index` and `tree_diff` without
/// `index_from_tree`, `index_to_map`, or `all_paths: BTreeSet`.
fn collect_updates_with_sparse(
    policy: &SparsePolicy,
    current_index: &gix::index::State,
    tree_diff: &BTreeMap<BString, TreeDiffEntry>,
    after_tree_cache: &mut TreeLookupCache<'_>,
    protect: gix::validate::path::component::Options,
) -> Result<Vec<SparseUpdate>, SparseMergeError> {
    let mut probe = gix::index::State::new(current_index.object_hash());
    for_each_merged_index_and_diff(current_index, tree_diff, |path, cur, diff| {
        if let Some(d) = diff {
            if let Some(a) = d.after {
                probe.dangerously_push_entry(Stat::default(), a.id, Flags::empty(), a.mode, path);
            }
        } else if let Some(c) = cur {
            probe.dangerously_push_entry(Stat::default(), c.id, Flags::empty(), c.mode, path);
        }
        Ok(())
    })?;

    let case = if policy.ignore_case {
        gix::glob::pattern::Case::Fold
    } else {
        gix::glob::pattern::Case::Sensitive
    };
    gix::worktree::sparse::apply_patterns(
        &mut probe,
        &policy.patterns,
        &policy.source_path,
        policy.cone,
        case,
    )
    .map_err(|e| SparseMergeError::Other(format!("evaluate sparse patterns: {e}")))?;

    let mut updates = Vec::new();
    let probe_entries = probe.entries();
    let mut probe_idx = 0usize;
    for_each_merged_index_and_diff(current_index, tree_diff, |path, cur, diff| {
        let cur_snap = cur.map(|c| TreeEntry {
            id: c.id,
            mode: c.mode,
        });
        let was_omitted = cur.is_some_and(|e| e.flags.contains(Flags::SKIP_WORKTREE));
        if let Some(d) = diff {
            let omitted = if d.after.is_some() {
                let o = probe_entries[probe_idx]
                    .flags
                    .contains(Flags::SKIP_WORKTREE);
                probe_idx += 1;
                o
            } else {
                false
            };
            validate_path_components(path, d.after.or(d.before).map(|e| e.mode), protect)?;
            if d.before != cur_snap && d.after != cur_snap {
                return Err(SparseMergeError::StagedConflict(
                    path.to_str_lossy().into_owned(),
                ));
            }
            updates.push(SparseUpdate {
                path: path.to_owned(),
                omitted,
                next: d.after,
                current: cur_snap,
            });
        } else if let Some(c) = cur {
            let omitted = probe_entries[probe_idx]
                .flags
                .contains(Flags::SKIP_WORKTREE);
            probe_idx += 1;
            if omitted != was_omitted {
                if let Some(a_entry) = after_tree_cache.lookup_leaf(path)? {
                    validate_path_components(path, Some(a_entry.mode), protect)?;
                    if Some(a_entry) != cur_snap {
                        return Err(SparseMergeError::StagedConflict(
                            path.to_str_lossy().into_owned(),
                        ));
                    }
                    updates.push(SparseUpdate {
                        path: path.to_owned(),
                        omitted,
                        next: Some(a_entry),
                        current: Some(TreeEntry {
                            id: c.id,
                            mode: c.mode,
                        }),
                    });
                }
            }
        }
        Ok(())
    })?;
    debug_assert_eq!(probe_idx, probe_entries.len());
    Ok(updates)
}

/// Validate smudge filters and `working-tree-encoding` ONLY on non-omitted
/// regular files. Omitted files with unknown encodings MUST NOT block
/// checkout/merge.
fn preflight_smudge_filters(
    eval_repo: &gix::Repository,
    after_attr_index: &gix::index::State,
    updates: &[SparseUpdate],
    smudge_indices: &[usize],
    external_filters: &HashMap<String, HashSet<String>>,
    pipeline: &mut gix_filter::Pipeline,
) -> Result<(), SparseMergeError> {
    let mut after_stack = eval_repo
        .attributes_only(after_attr_index, AttrSource::IdMapping)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?
        .detach();
    let mut attr_out = after_stack.selected_attribute_matches(["filter"]);
    for &idx in smudge_indices {
        let path = updates[idx].path.as_bstr();
        let blob_id = updates[idx]
            .next
            .expect("smudge_indices only contains entries with next")
            .id;
        let entry = after_stack
            .at_entry(path, Some(EntryKind::Blob.into()), &eval_repo.objects)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        entry.matching_attributes(&mut attr_out);
        if let Some(driver) =
            matched_external_filter(&attr_out, external_filters, ExternalFilterDirection::Smudge)
        {
            return Err(SparseMergeError::ExternalFilter {
                path: path.to_str_lossy().into_owned(),
                driver,
            });
        }
        let blob = eval_repo
            .find_blob(blob_id)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        let converted = pipeline
            .convert_to_worktree(
                &blob.data,
                path,
                &mut |p, out| {
                    if let Ok(e) =
                        after_stack.at_entry(p, Some(EntryKind::Blob.into()), &eval_repo.objects)
                    {
                        e.matching_attributes(out);
                    }
                },
                gix_filter::pipeline::convert::to_worktree::Options {
                    can_delay: gix_filter::driver::apply::Delay::Forbid,
                    unknown_encoding:
                        gix_filter::pipeline::convert::to_worktree::UnknownEncoding::Fail,
                },
            )
            .map_err(|e| {
                SparseMergeError::Other(format!(
                    "encoding/smudge preflight failed for '{}': {e}",
                    path
                ))
            })?;
        if let gix_filter::pipeline::convert::ToWorktreeOutcome::Process(
            gix_filter::driver::apply::MaybeDelayed::Immediate(mut s),
        ) = converted
        {
            let mut sink = Vec::new();
            s.read_to_end(&mut sink).map_err(|e| {
                SparseMergeError::Other(format!("encoding preflight '{}': {e}", path))
            })?;
        }
    }
    Ok(())
}

pub(super) fn plan_sparse_transition(
    opened: &OpenedRepository,
    eval_repo: &gix::Repository,
    workdir: &Path,
    before_tree_id: gix::ObjectId,
    after_tree_id: gix::ObjectId,
    current_index: &gix::index::State,
    is_merge: bool,
) -> Result<SparsePlan, SparseMergeError> {
    let policy = read_sparse_policy(opened)?;
    let protect = protect_options_from_records(&opened.effective_records)?;
    let tree_diff = diff_tree_entries(eval_repo, before_tree_id, after_tree_id, protect)?;

    if is_merge {
        check_staged_vs_baseline(
            eval_repo,
            before_tree_id,
            current_index,
            Some(&tree_diff),
            protect,
        )?;
    }

    let filemode = last_bool(&opened.effective_records, "core.filemode", true)
        .map_err(SparseMergeError::Other)?;
    let symlinks = last_bool(&opened.effective_records, "core.symlinks", true)
        .map_err(SparseMergeError::Other)?;
    let external_filters = configured_external_filters(&opened.effective_records);
    let filter_opts = safe_filter_options_from_records(&opened.effective_records)
        .map_err(SparseMergeError::Other)?;

    let mut after_tree_cache = TreeLookupCache::new(eval_repo, after_tree_id, protect);

    // Pass 1 (in-memory only): identify all changed/transitioning paths,
    // validate repository-relative path syntax, and check staged conflicts.
    let updates = if !policy.enabled {
        collect_updates_without_sparse(current_index, &tree_diff, protect)?
    } else {
        collect_updates_with_sparse(
            &policy,
            current_index,
            &tree_diff,
            &mut after_tree_cache,
            protect,
        )?
    };

    // Refuse symlinked (or non-directory) parent components for any planned
    // filesystem operation unless that exact prefix is a tracked entry
    // scheduled for deletion in step 1. Run this BEFORE
    // `check_worktree_path_clean` touches disk so symlinked parents inside the
    // worktree are never traversed or read.
    let scheduled_deletes: HashSet<&[u8]> = updates
        .iter()
        .filter(|u| (u.omitted || u.next.is_none()) && u.current.is_some())
        .map(|u| u.path.as_bytes())
        .collect();
    for u in &updates {
        check_no_symlinked_parents(workdir, u.path.as_bytes(), &scheduled_deletes)
            .map_err(SparseMergeError::Other)?;
    }

    let mut pipeline =
        gix_filter::Pipeline::new(Default::default(), eval_repo.object_hash(), filter_opts);
    let mut selected: Vec<usize> = Vec::new();
    let mut replace_dirs: Vec<usize> = Vec::new();
    let mut smudge_indices: Vec<usize> = Vec::new();

    // Pass 2: inspect worktree paths via directory-FD-anchored `*at` calls
    // (preventing parent-symlink TOCTOU between preflight and reads).
    {
        let mut clean_ctx = CleanCheckCtx {
            eval_repo,
            workdir,
            filemode,
            symlinks,
            scheduled_deletes: &scheduled_deletes,
            case_renames: CaseRenameLookup::new(
                &updates,
                current_index,
                &tree_diff,
                &mut after_tree_cache,
                is_merge,
            ),
            external_filters: &external_filters,
            current_index,
            attr_stack: None,
            pipeline: &mut pipeline,
        };
        for (idx, u) in updates.iter().enumerate() {
            let state = check_worktree_path_clean(
                &mut clean_ctx,
                u.path.as_bstr(),
                u.current,
                u.next.is_some(),
            )?;
            let present = state == WorktreePathState::Present;

            if !u.omitted || present {
                selected.push(idx);
            }
            if state == WorktreePathState::CleanDirToReplace && !u.omitted && u.next.is_some() {
                replace_dirs.push(idx);
            }
            if !u.omitted {
                if let Some(next_entry) = u.next {
                    if next_entry.mode == Mode::FILE || next_entry.mode == Mode::FILE_EXECUTABLE {
                        smudge_indices.push(idx);
                    }
                }
            }
        }
    }

    // Validate smudge filters and working-tree-encoding ONLY on non-omitted regular files!
    // Omitted files with unknown encodings MUST NOT block checkout/merge!
    let has_regular_writes = !smudge_indices.is_empty();
    let after_attr_index = if has_regular_writes {
        after_tree_cache.build_attr_index(
            smudge_indices
                .iter()
                .map(|&idx| updates[idx].path.as_bstr()),
            policy.ignore_case,
        )?
    } else {
        gix::index::State::new(eval_repo.object_hash())
    };

    if has_regular_writes {
        preflight_smudge_filters(
            eval_repo,
            &after_attr_index,
            &updates,
            &smudge_indices,
            &external_filters,
            &mut pipeline,
        )?;
    }

    Ok(SparsePlan {
        updates,
        selected,
        replace_dirs,
        after_attr_index,
        has_regular_writes,
        #[cfg(test)]
        lookup_stats: after_tree_cache.stats,
    })
}

fn check_worktree_path_clean(
    ctx: &mut CleanCheckCtx<'_, '_>,
    path: &BStr,
    current_entry: Option<TreeEntry>,
    has_next: bool,
) -> Result<WorktreePathState, SparseMergeError> {
    let Some(leaf) = inspect_worktree_entry(ctx.workdir, path.as_bytes(), ctx.scheduled_deletes)
        .map_err(SparseMergeError::Other)?
    else {
        return Ok(WorktreePathState::Absent);
    };
    let stat = leaf.stat();

    let Some(entry) = current_entry else {
        // Directory-to-file transition: allow an existing directory when every
        // file inside it (recursively, without following symlinks) is tracked
        // and scheduled for deletion.
        if has_next && stat.kind == WorktreeEntryKind::Dir {
            match leaf
                .check_dir_only_scheduled_deletes(path.as_bytes(), ctx.scheduled_deletes)
                .map_err(|e| SparseMergeError::Other(e.to_string()))?
            {
                DirCleanliness::Clean => return Ok(WorktreePathState::CleanDirToReplace),
                DirCleanliness::Dirty(dirty_path) => {
                    return Err(SparseMergeError::DirtyWorktree(format!(
                        "checkout would overwrite untracked or ignored path \"{}\"",
                        String::from_utf8_lossy(&dirty_path)
                    )));
                }
            }
        }
        // Untracked path exists on disk! Check for case-only rename alias first.
        if has_next && stat.kind != WorktreeEntryKind::Dir {
            if let Some((cand_path, cand_entry)) = ctx.case_renames.find_inode_alias(
                ctx.workdir,
                path,
                stat.dev,
                stat.ino,
                ctx.scheduled_deletes,
            )? {
                return check_worktree_path_clean(
                    ctx,
                    cand_path.as_bstr(),
                    Some(cand_entry),
                    false,
                );
            }
        }
        return Err(SparseMergeError::DirtyWorktree(format!(
            "checkout would overwrite untracked or ignored path \"{}\"",
            path
        )));
    };

    if entry.mode == Mode::COMMIT && stat.kind == WorktreeEntryKind::Dir {
        let is_empty = leaf.is_empty_dir().map_err(|e| {
            let raw = e.raw_os_error().unwrap_or(0);
            if raw == libc::ELOOP || raw == libc::ENOTDIR {
                SparseMergeError::DirtyWorktree(format!(
                    "checkout would overwrite changed file type at \"{}\"",
                    path
                ))
            } else {
                SparseMergeError::Other(e.to_string())
            }
        })?;
        if !is_empty {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite non-empty submodule directory \"{}\"",
                path
            )));
        }
        return Ok(WorktreePathState::Present);
    }

    if entry.mode == Mode::SYMLINK && stat.kind == WorktreeEntryKind::Symlink {
        let target_bytes = leaf.read_link().map_err(|e| {
            if e.raw_os_error() == Some(libc::EINVAL) {
                SparseMergeError::DirtyWorktree(format!(
                    "checkout would overwrite changed file type at \"{}\"",
                    path
                ))
            } else {
                SparseMergeError::Other(e.to_string())
            }
        })?;
        let id = gix::objs::compute_hash(
            ctx.eval_repo.object_hash(),
            gix::objs::Kind::Blob,
            &target_bytes,
        )
        .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        if id != entry.id {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite dirty path \"{}\"",
                path
            )));
        }
        return Ok(WorktreePathState::Present);
    }

    if entry.mode == Mode::SYMLINK && !ctx.symlinks && stat.kind == WorktreeEntryKind::File {
        // When `core.symlinks = false`, Git materializes symlinks as plain
        // regular files containing raw target bytes without clean filters or
        // executable-bit checks.
        let (mut file, opened_meta) = leaf.open_regular_file().map_err(|e| match e {
            SafeFsError::NotRegularFile => SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite changed file type at \"{}\"",
                path
            )),
            other => SparseMergeError::Other(other.to_string()),
        })?;
        let mut raw = Vec::with_capacity(opened_meta.len().min(4 << 20) as usize);
        file.read_to_end(&mut raw)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        let id = gix::objs::compute_hash(ctx.eval_repo.object_hash(), gix::objs::Kind::Blob, &raw)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        if id != entry.id {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite dirty path \"{}\"",
                path
            )));
        }
        return Ok(WorktreePathState::Present);
    }

    if (entry.mode == Mode::FILE || entry.mode == Mode::FILE_EXECUTABLE)
        && stat.kind == WorktreeEntryKind::File
    {
        // Lazily build attribute stack for current_index only when inspecting a regular file.
        let cur_stack = match &mut ctx.attr_stack {
            Some(stack) => stack,
            slot @ None => {
                let built = ctx
                    .eval_repo
                    .attributes_only(ctx.current_index, AttrSource::IdMapping)
                    .map_err(|e| SparseMergeError::Other(e.to_string()))?
                    .detach();
                slot.insert(built)
            }
        };

        // Refuse external clean/process filters on this path.
        let mut attr_out = cur_stack.selected_attribute_matches(["filter"]);
        let platform = cur_stack
            .at_entry(path, Some(EntryKind::Blob.into()), &ctx.eval_repo.objects)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        platform.matching_attributes(&mut attr_out);
        if let Some(driver) = matched_external_filter(
            &attr_out,
            ctx.external_filters,
            ExternalFilterDirection::Clean,
        ) {
            return Err(SparseMergeError::ExternalFilter {
                path: path.to_str_lossy().into_owned(),
                driver,
            });
        }

        // Single-open parent-FD-anchored O_NOFOLLOW | O_NONBLOCK read!
        let (mut file, opened_meta) = leaf.open_regular_file().map_err(|e| match e {
            SafeFsError::NotRegularFile => SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite changed file type at \"{}\"",
                path
            )),
            other => SparseMergeError::Other(other.to_string()),
        })?;
        if ctx.filemode
            && ((opened_meta.mode() & 0o111 != 0) != (entry.mode == Mode::FILE_EXECUTABLE))
        {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite dirty mode at \"{}\"",
                path
            )));
        }
        let mut raw = Vec::with_capacity(opened_meta.len().min(4 << 20) as usize);
        file.read_to_end(&mut raw)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;

        // Clean through gix-filter (native CRLF + working-tree-encoding) and hash!
        let rel_os =
            gix::path::from_bstr(path).map_err(|e| SparseMergeError::Other(e.to_string()))?;
        let mut cleaned = Vec::new();
        let outcome = ctx
            .pipeline
            .convert_to_git(
                std::io::Cursor::new(raw.as_slice()),
                rel_os.as_ref(),
                &mut |p, out| {
                    if let Ok(e) =
                        cur_stack.at_entry(p, Some(EntryKind::Blob.into()), &ctx.eval_repo.objects)
                    {
                        e.matching_attributes(out);
                    }
                },
                &mut |_buf| Ok(None),
            )
            .map_err(|e| {
                SparseMergeError::Other(format!("clean sparse content '{}': {e}", path))
            })?;
        match outcome {
            gix_filter::pipeline::convert::ToGitOutcome::Unchanged(_) => {
                cleaned = raw;
            }
            gix_filter::pipeline::convert::ToGitOutcome::Buffer(b) => {
                cleaned.extend_from_slice(b);
            }
            gix_filter::pipeline::convert::ToGitOutcome::Process(mut s) => {
                s.read_to_end(&mut cleaned)
                    .map_err(|e| SparseMergeError::Other(e.to_string()))?;
            }
        }
        let id =
            gix::objs::compute_hash(ctx.eval_repo.object_hash(), gix::objs::Kind::Blob, &cleaned)
                .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        if id != entry.id {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite dirty path \"{}\"",
                path
            )));
        }
        return Ok(WorktreePathState::Present);
    }

    Err(SparseMergeError::DirtyWorktree(format!(
        "checkout would overwrite changed file type at \"{}\"",
        path
    )))
}

pub(super) fn apply_sparse_plan(
    opened: &OpenedRepository,
    workdir: &Path,
    current_index: &gix::index::State,
    plan: &SparsePlan,
) -> Result<(), SparseMergeError> {
    validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())
        .map_err(SparseMergeError::Other)?;
    let filemode = last_bool(&opened.effective_records, "core.filemode", true)
        .map_err(SparseMergeError::Other)?;
    let symlinks = last_bool(&opened.effective_records, "core.symlinks", true)
        .map_err(SparseMergeError::Other)?;
    let mut attr_prepared = if plan.has_regular_writes {
        Some(
            opened
                .repo
                .attributes_only(&plan.after_attr_index, AttrSource::IdMapping)
                .map_err(|e| SparseMergeError::Other(e.to_string()))?
                .detach(),
        )
    } else {
        None
    };
    let mut pipeline = if plan.has_regular_writes {
        let filter_opts = safe_filter_options_from_records(&opened.effective_records)
            .map_err(SparseMergeError::Other)?;
        Some(gix_filter::Pipeline::new(
            Default::default(),
            opened.repo.object_hash(),
            filter_opts,
        ))
    } else {
        None
    };

    // 1. Delete removed or newly contracted files BEFORE writing new/case-renamed files!
    for &idx in &plan.selected {
        let u = &plan.updates[idx];
        if u.omitted || u.next.is_none() {
            let removed = remove_worktree_entry(workdir, u.path.as_bytes())
                .map_err(SparseMergeError::Other)?;
            if removed {
                prune_empty_parents(workdir, u.path.as_bytes());
            }
        }
    }

    // 1b. Clear any remaining empty directory trees at paths transitioning from
    //     a directory to a file, symlink, or submodule (for example, nested
    //     empty subdirectories or directories left behind when deleted tracked
    //     files were already absent from disk).
    for &idx in &plan.replace_dirs {
        remove_worktree_empty_dir_tree(workdir, plan.updates[idx].path.as_bytes())
            .map_err(SparseMergeError::Other)?;
    }

    // 2. Write selected (non-omitted) target files to worktree!
    let mut buf = Vec::new();
    for &idx in &plan.selected {
        let u = &plan.updates[idx];
        if u.omitted {
            continue;
        }
        let Some(target) = u.next else {
            continue;
        };
        let path = &u.path;
        if target.mode == Mode::COMMIT {
            ensure_worktree_empty_dir(workdir, path.as_bytes(), true)
                .map_err(SparseMergeError::Other)?;
            continue;
        }
        let blob = opened
            .repo
            .find_blob(target.id)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        if target.mode == Mode::SYMLINK {
            if symlinks {
                write_worktree_symlink(workdir, path.as_bytes(), &blob.data, true)
                    .map_err(SparseMergeError::Other)?;
            } else {
                let perm = if filemode { Some(0o644) } else { None };
                write_worktree_file(workdir, path.as_bytes(), &blob.data, true, perm)
                    .map_err(SparseMergeError::Other)?;
            }
        } else {
            let attr_stack = attr_prepared
                .as_mut()
                .expect("has_regular_writes must be true for regular file writes");
            let pipeline = pipeline
                .as_mut()
                .expect("has_regular_writes must be true for regular file writes");
            buf.clear();
            let converted = pipeline
                .convert_to_worktree(
                    &blob.data,
                    path.as_bstr(),
                    &mut |p, out| {
                        if let Ok(e) = attr_stack.at_entry(
                            p,
                            Some(EntryKind::Blob.into()),
                            &opened.repo.objects,
                        ) {
                            e.matching_attributes(out);
                        }
                    },
                    gix_filter::pipeline::convert::to_worktree::Options {
                        can_delay: gix_filter::driver::apply::Delay::Forbid,
                        unknown_encoding:
                            gix_filter::pipeline::convert::to_worktree::UnknownEncoding::Fail,
                    },
                )
                .map_err(|e| SparseMergeError::Other(e.to_string()))?;
            match converted {
                gix_filter::pipeline::convert::ToWorktreeOutcome::Unchanged(d) => {
                    buf.extend_from_slice(d)
                }
                gix_filter::pipeline::convert::ToWorktreeOutcome::Buffer(d) => {
                    buf.extend_from_slice(d)
                }
                gix_filter::pipeline::convert::ToWorktreeOutcome::Process(
                    gix_filter::driver::apply::MaybeDelayed::Immediate(mut s),
                ) => {
                    s.read_to_end(&mut buf)
                        .map_err(|e| SparseMergeError::Other(e.to_string()))?;
                }
                gix_filter::pipeline::convert::ToWorktreeOutcome::Process(
                    gix_filter::driver::apply::MaybeDelayed::Delayed(_),
                ) => {
                    return Err(SparseMergeError::Other(format!(
                        "unexpected delayed filter for '{}'",
                        path
                    )));
                }
            }
            let perm = if filemode {
                Some(if target.mode == Mode::FILE_EXECUTABLE {
                    0o755
                } else {
                    0o644
                })
            } else {
                None
            };
            write_worktree_file(workdir, path.as_bytes(), &buf, true, perm)
                .map_err(SparseMergeError::Other)?;
        }
    }

    // 3. Build and write updated exact-case index directly by two-pointer merging
    //    the already-sorted `current_index` and sorted `plan.updates`, preserving
    //    ASSUME_VALID, SKIP_WORKTREE, and untouched Stat metadata without cloning
    //    the index into maps or re-sorting.
    let mut next_state = gix::index::State::new(opened.repo.object_hash());
    let cur_entries = current_index.entries();
    let mut cur_idx = 0usize;
    let mut upd_idx = 0usize;
    let push_update = |state: &mut gix::index::State, upd: &SparseUpdate| {
        if let Some(next_entry) = upd.next {
            let mut flags = Flags::empty();
            if upd.omitted {
                flags |= Flags::SKIP_WORKTREE | Flags::EXTENDED;
            }
            state.dangerously_push_entry(
                Stat::default(),
                next_entry.id,
                flags,
                next_entry.mode,
                upd.path.as_bstr(),
            );
        }
    };

    loop {
        while cur_idx < cur_entries.len()
            && cur_entries[cur_idx].stage() != gix::index::entry::Stage::Unconflicted
        {
            cur_idx += 1;
        }
        match (cur_entries.get(cur_idx), plan.updates.get(upd_idx)) {
            (Some(c), Some(upd)) => {
                let c_path = c.path(current_index);
                match c_path.cmp(upd.path.as_bstr()) {
                    Ordering::Less => {
                        next_state.dangerously_push_entry(c.stat, c.id, c.flags, c.mode, c_path);
                        cur_idx += 1;
                    }
                    Ordering::Equal => {
                        push_update(&mut next_state, upd);
                        cur_idx += 1;
                        upd_idx += 1;
                    }
                    Ordering::Greater => {
                        push_update(&mut next_state, upd);
                        upd_idx += 1;
                    }
                }
            }
            (Some(c), None) => {
                next_state.dangerously_push_entry(
                    c.stat,
                    c.id,
                    c.flags,
                    c.mode,
                    c.path(current_index),
                );
                cur_idx += 1;
            }
            (None, Some(upd)) => {
                push_update(&mut next_state, upd);
                upd_idx += 1;
            }
            (None, None) => break,
        }
    }
    debug_assert!(
        next_state
            .entries()
            .windows(2)
            .all(|w| w[0].path(&next_state) < w[1].path(&next_state)),
        "merged index state must remain strictly sorted"
    );

    let index_path = opened.git_dir.join("index");
    let mut index_file = gix::index::File::from_state(next_state, index_path);
    index_file
        .write(Default::default(), Default::default())
        .map_err(|e| SparseMergeError::Other(format!("write sparse index: {e}")))?;
    Ok(())
}

pub(super) fn prune_empty_parents(root: &Path, rel_path: &[u8]) {
    let mut cur = rel_path;
    while let Some(slash) = cur.iter().rposition(|&b| b == b'/') {
        cur = &cur[..slash];
        if cur.is_empty() {
            break;
        }
        match remove_worktree_empty_dir(root, cur) {
            Ok(true) => continue,
            Ok(false) | Err(_) => break,
        }
    }
}
