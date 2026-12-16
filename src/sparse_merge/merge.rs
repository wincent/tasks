use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;

use gix::attrs;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::filter::plumbing as gix_filter;
use gix::merge::blob::builtin_driver::text::Labels;
use gix::merge::plumbing as gix_merge;
use gix::objs::tree::EntryKind;
use gix::prelude::Write as ObjWrite;
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{ConfigRecord, OpenedRepository};
use crate::safe_fs::{SafeFsError, open_regular_truncate};
use crate::transactions::validate_index_format_file;
use crate::worktrees::safe_filter_options_from_records;

use super::transition::{apply_sparse_plan, plan_sparse_transition};
use super::tree::{check_staged_vs_baseline, validate_three_way_merge_inputs};
use super::{
    MergeTreeIds, SparseMergeError, index_has_conflicts, last_string, protect_options_from_records,
};

/// Sparse-aware in-memory merge (Slice 3).
///
/// Key properties:
/// 1. Runs all merge planning inside `repo.clone().with_object_memory()` — ZERO
///    writes and ZERO freshening to the real ODB on failure!
/// 2. Refuses configured external merge drivers (including `merge.default`,
///    builtin-name shadowing `text`/`binary`/`union`, and renamed paths) WITHOUT
///    a process-global mutex and WITHOUT falling back to text merge!
/// 3. Refuses conflicts anywhere (including outside sparse selection), staged
///    conflicts, dirty/untracked/ignored worktree files, and external filters
///    BEFORE touching `MERGE_HEAD`, the real ODB, the index, or the worktree!
/// 4. Preserves sparse omissions (`SKIP_WORKTREE`) and `ASSUME_VALID` flags on
///    untouched entries, and handles case-only renames under `core.ignoreCase`.
pub fn merge_clean_into_index(
    opened: &OpenedRepository,
    their_commit_id: gix::ObjectId,
) -> Result<gix::ObjectId, SparseMergeError> {
    let workdir = opened
        .work_dir
        .as_deref()
        .ok_or_else(|| SparseMergeError::Other("merge requires a worktree".to_string()))?;

    let head_commit = opened
        .repo
        .head_commit()
        .map_err(|e| SparseMergeError::Other(format!("read HEAD commit: {e}")))?;
    let our_commit_id = head_commit.id;
    let our_tree_id = head_commit
        .tree_id()
        .map_err(|e| SparseMergeError::Other(format!("read HEAD tree: {e}")))?
        .detach();
    let their_tree_id = opened
        .repo
        .find_commit(their_commit_id)
        .map_err(|e| SparseMergeError::Other(format!("read theirs commit: {e}")))?
        .tree_id()
        .map_err(|e| SparseMergeError::Other(format!("read theirs tree: {e}")))?
        .detach();

    // Validate index format before opening so split/sparse/unknown extensions fail closed.
    validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())
        .map_err(SparseMergeError::Other)?;
    // Load fresh on-disk index (exact-case byte-ordered in gix!).
    let current_index = opened
        .repo
        .open_index()
        .map_err(|e| SparseMergeError::Other(format!("open index: {e}")))?;
    if index_has_conflicts(&current_index) {
        return Err(SparseMergeError::Other(
            "checkout requires an index without conflicts".to_string(),
        ));
    }

    // In-memory ODB quarantine: `with_object_memory()` intercepts ALL writes
    // in RAM and forwards reads to the real ODB (loose/packed/alternates)
    // without EVER writing or freshening a single object on disk!
    let mut mem_repo = opened.repo.clone();
    mem_repo.objects.enable_object_memory();

    let bases = mem_repo
        .merge_bases_many(our_commit_id, &[their_commit_id])
        .map_err(|e| SparseMergeError::Other(format!("resolve merge base: {e}")))?;
    let base_tree_id = match bases.as_slice() {
        [] => gix::ObjectId::empty_tree(mem_repo.object_hash()),
        [base] => mem_repo
            .find_commit(base.detach())
            .map_err(|e| SparseMergeError::Other(format!("read merge base: {e}")))?
            .tree_id()
            .map_err(|e| SparseMergeError::Other(format!("read merge base tree: {e}")))?
            .detach(),
        _ => return Err(SparseMergeError::MultipleMergeBases),
    };

    let protect = protect_options_from_records(&opened.effective_records)?;
    let merge_trees = MergeTreeIds {
        base: base_tree_id,
        ours: our_tree_id,
        theirs: their_tree_id,
    };

    // 0. Validate changed raw entries in the original three-way inputs BEFORE
    //    `gix` diff/merge planning can normalize noncanonical modes, split raw
    //    '/' filenames, drop empty protected directories, or re-sort entries.
    validate_three_way_merge_inputs(&mem_repo, merge_trees, protect)?;

    let mut tree_opts: gix_merge::tree::Options = mem_repo
        .tree_merge_options()
        .map_err(|e| SparseMergeError::Other(format!("read merge options: {e}")))?
        .into();
    tree_opts.fail_on_conflict = Some(gix_merge::tree::TreatAsUnresolved::git());

    // 1. Preflight external merge drivers on every 3-way touched path (including
    //    renames!) BEFORE running `gix_merge::tree`, using the exact rewrite
    //    settings from `tree_merge_options()` (`merge.renames` / `merge.renameLimit`).
    let external_merge_drivers = configured_external_merge_drivers(&opened.effective_records);
    let default_driver = last_string(&opened.effective_records, "merge.default");
    if !external_merge_drivers.is_empty() {
        preflight_external_merge_drivers(
            &mem_repo,
            merge_trees,
            &current_index,
            &external_merge_drivers,
            default_driver.as_deref(),
            tree_opts.rewrites,
        )?;
    }

    // 2. Run 3-way merge strictly in memory with ZERO external merge drivers and
    //    ZERO external filter drivers!
    let filter_opts = safe_filter_options_from_records(&opened.effective_records)
        .map_err(SparseMergeError::Other)?;
    let attrs = mem_repo
        .attributes_only(&current_index, AttrSource::IdMapping)
        .map_err(|e| SparseMergeError::Other(format!("load merge attributes: {e}")))?
        .detach();
    let filter_pipe =
        gix_filter::Pipeline::new(Default::default(), mem_repo.object_hash(), filter_opts);
    let merge_pipe =
        gix_merge::blob::Pipeline::new(Default::default(), filter_pipe, Default::default());
    let mut blob_merge = gix_merge::blob::Platform::new(
        merge_pipe,
        gix_merge::blob::pipeline::Mode::ToGit,
        attrs,
        Vec::new(), // Hard guarantee: NEVER spawn external merge drivers!
        gix_merge::blob::platform::Options {
            default_driver: default_driver
                .as_deref()
                .filter(|d| matches!(*d, "text" | "binary" | "union"))
                .map(BString::from),
        },
    );

    let mut diff_cache = mem_repo
        .diff_resource_cache_for_tree_diff()
        .map_err(|e| SparseMergeError::Other(format!("init diff cache: {e}")))?;

    let mut newly_written_blobs: Vec<(gix::ObjectId, Vec<u8>)> = Vec::new();
    let outcome = gix_merge::tree(
        &base_tree_id,
        &our_tree_id,
        &their_tree_id,
        Labels {
            ancestor: Some("base".into()),
            current: Some("ours".into()),
            other: Some("theirs".into()),
        },
        &mem_repo,
        |buf| {
            let id = ObjWrite::write_buf(&mem_repo, gix::objs::Kind::Blob, buf)?;
            newly_written_blobs.push((id, buf.to_vec()));
            Ok(id)
        },
        &mut Default::default(),
        &mut diff_cache,
        &mut blob_merge,
        gix_merge::tree::Context::default(),
        tree_opts,
    )
    .map_err(|e| SparseMergeError::Other(format!("plan sparse merge: {e}")))?;

    // Check staged conflicts BEFORE reporting merge conflicts.
    if outcome.has_unresolved_conflicts(gix_merge::tree::TreatAsUnresolved::git()) {
        // Still check if current index has staged conflicts vs baseline first.
        check_staged_vs_baseline(&mem_repo, our_tree_id, &current_index, None, protect)?;
        return Err(SparseMergeError::Conflict);
    }

    let mut editor = outcome.tree;
    let mut newly_written_trees: Vec<(gix::ObjectId, Vec<u8>)> = Vec::new();
    let merged_tree_id = editor
        .write(|tree| -> Result<gix::ObjectId, String> {
            use gix::objs::WriteTo;
            let mut raw = Vec::new();
            tree.write_to(&mut raw).map_err(|e| e.to_string())?;
            let id = ObjWrite::write_buf(&mem_repo, gix::objs::Kind::Tree, &raw)
                .map_err(|e| e.to_string())?;
            newly_written_trees.push((id, raw));
            Ok(id)
        })
        .map_err(|e| SparseMergeError::Other(format!("write in-memory merged tree: {e}")))?;

    // 3. Plan sparse merge (exact-case diff, staged check, dirty worktree check,
    //    external filter & working-tree-encoding validation ONLY on selected files!).
    let plan = plan_sparse_transition(
        opened,
        &mem_repo,
        workdir,
        our_tree_id,
        merged_tree_id,
        &current_index,
        true,
    )?;

    // Preflight that MERGE_HEAD is not already a symlink, FIFO, or directory
    // before persisting merged objects into the real ODB. The actual write in
    // step 4(b) still uses `open_regular_truncate` (`O_NOFOLLOW | O_NONBLOCK` +
    // `fstat`) so concurrent swaps cannot bypass regular-file verification.
    let merge_head_path = opened.git_dir.join("MERGE_HEAD");
    if let Ok(meta) = fs::symlink_metadata(&merge_head_path) {
        if !meta.file_type().is_file() {
            return Err(SparseMergeError::Other(format!(
                "write MERGE_HEAD: {}",
                SafeFsError::NotRegularFile
            )));
        }
    }

    // 4. COMMIT PHASE: All preflight checks succeeded!
    //    a) Persist newly merged blobs AND newly created trees from RAM into the real ODB.
    for (expected_id, data) in &newly_written_blobs {
        if opened
            .repo
            .try_find_object(*expected_id)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?
            .is_none()
        {
            let written = opened
                .repo
                .write_blob(data)
                .map_err(|e| SparseMergeError::Other(format!("persist merged blob: {e}")))?
                .detach();
            debug_assert_eq!(written, *expected_id);
        }
    }
    for (expected_id, raw_tree) in &newly_written_trees {
        if opened
            .repo
            .try_find_object(*expected_id)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?
            .is_none()
        {
            let written = ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Tree, raw_tree)
                .map_err(|e| SparseMergeError::Other(format!("persist merged tree: {e}")))?;
            debug_assert_eq!(written, *expected_id);
        }
    }
    //    b) Write MERGE_HEAD fail-closed (`O_NOFOLLOW | O_NONBLOCK` + `fstat`).
    let mut merge_head = open_regular_truncate(&merge_head_path, 0o644)
        .map_err(|e| SparseMergeError::Other(format!("write MERGE_HEAD: {e}")))?;
    merge_head
        .write_all(format!("{their_commit_id}\n").as_bytes())
        .map_err(|e| SparseMergeError::Other(format!("write MERGE_HEAD: {e}")))?;

    //    c) Apply worktree updates + write updated index preserving sparse flags!
    apply_sparse_plan(opened, workdir, &current_index, &plan)?;

    Ok(merged_tree_id)
}

/// Extract configured non-empty `merge.<name>.driver` entries.
fn configured_external_merge_drivers(records: &[ConfigRecord]) -> HashSet<String> {
    let mut set = HashSet::new();
    for rec in records {
        let Some(rest) = rec.key.strip_prefix("merge.") else {
            continue;
        };
        let Some(name) = rest.strip_suffix(".driver") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let non_empty = rec.value.as_deref().is_some_and(|v| !v.trim().is_empty());
        if non_empty {
            set.insert(name.to_owned());
        } else {
            set.remove(name);
        }
    }
    set
}

#[derive(Debug, Default)]
pub(super) struct TreeSideChanges {
    /// Changes to paths present in the base tree (`Modification` or non-copy
    /// `Rewrite`): `source_location -> (dest_location, blob_id)`.
    base_changes: HashMap<BString, (BString, gix::ObjectId)>,
    /// Newly added paths (including copy rewrites, which `gix_merge::tree`
    /// treats as additions): `location -> blob_id`.
    additions: HashMap<BString, gix::ObjectId>,
}

impl TreeSideChanges {
    pub(super) fn record_change(&mut self, change: gix::object::tree::diff::ChangeDetached) {
        use gix::object::tree::diff::ChangeDetached;
        match change {
            ChangeDetached::Addition {
                location,
                entry_mode,
                id,
                ..
            } if entry_mode.is_blob() => {
                self.additions.insert(location, id);
            }
            ChangeDetached::Modification {
                location,
                entry_mode,
                id,
                ..
            } if entry_mode.is_blob() => {
                self.base_changes.insert(location.clone(), (location, id));
            }
            ChangeDetached::Rewrite {
                source_location,
                location,
                entry_mode,
                id,
                copy,
                ..
            } if entry_mode.is_blob() => {
                if copy {
                    self.additions.insert(location, id);
                } else {
                    self.base_changes.insert(source_location, (location, id));
                }
            }
            _ => {}
        }
    }

    fn destinations(&self) -> impl Iterator<Item = (&BStr, gix::ObjectId)> {
        self.base_changes
            .values()
            .map(|(dest, id)| (dest.as_bstr(), *id))
            .chain(
                self.additions
                    .iter()
                    .map(|(dest, id)| (dest.as_bstr(), *id)),
            )
    }
}

pub(super) fn collect_three_way_paths(
    our_changes: &TreeSideChanges,
    their_changes: &TreeSideChanges,
) -> BTreeSet<BString> {
    let mut three_way_paths: BTreeSet<BString> = BTreeSet::new();

    // Match changes originating from the same base path (modifications and renames).
    for (src, (ours_dest, ours_id)) in &our_changes.base_changes {
        if let Some((theirs_dest, theirs_id)) = their_changes.base_changes.get(src) {
            if ours_id != theirs_id {
                // Attribute path follows the rename destination (matching Git).
                // If both sides renamed to different destinations, check both.
                if ours_dest != src && theirs_dest != src && ours_dest != theirs_dest {
                    three_way_paths.insert(ours_dest.clone());
                    three_way_paths.insert(theirs_dest.clone());
                } else {
                    let attr_path = if theirs_dest != src {
                        theirs_dest
                    } else {
                        ours_dest
                    };
                    three_way_paths.insert(attr_path.clone());
                }
            }
        }
    }

    // Also check collisions at identical destination paths across both base
    // changes and additions (add/add, rename/add, copy/add, rename/rename-2to1).
    let mut our_dests: HashMap<&BStr, Vec<gix::ObjectId>> = HashMap::new();
    for (dest, id) in our_changes.destinations() {
        our_dests.entry(dest).or_default().push(id);
    }
    for (theirs_dest, theirs_id) in their_changes.destinations() {
        if let Some(ours_ids) = our_dests.get(theirs_dest) {
            if ours_ids.iter().any(|ours_id| *ours_id != theirs_id) {
                three_way_paths.insert(theirs_dest.to_owned());
            }
        }
    }

    three_way_paths
}

/// Preflight external merge drivers for all paths modified by BOTH sides
/// (including renames detected by `gix-diff`'s rewrite tracker!).
fn preflight_external_merge_drivers(
    mem_repo: &gix::Repository,
    trees: MergeTreeIds,
    current_index: &gix::index::State,
    external_drivers: &HashSet<String>,
    default_driver: Option<&str>,
    rewrites: Option<gix::diff::Rewrites>,
) -> Result<(), SparseMergeError> {
    let base_tree = mem_repo
        .find_tree(trees.base)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?;
    let our_tree = mem_repo
        .find_tree(trees.ours)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?;
    let their_tree = mem_repo
        .find_tree(trees.theirs)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?;

    // Collect base-path changes and additions for both sides using the exact
    // rewrite configuration from `tree_merge_options()`.
    let our_changes = collect_tree_changes_with_renames(mem_repo, &base_tree, &our_tree, rewrites)?;
    let their_changes =
        collect_tree_changes_with_renames(mem_repo, &base_tree, &their_tree, rewrites)?;

    // Build attribute stack over our tree (with nested .gitattributes!) AND check
    // destination paths where BOTH sides touched the same base/dest file.
    let mut attr_stack = mem_repo
        .attributes_only(current_index, AttrSource::IdMapping)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?
        .detach();
    let mut attr_out = attr_stack.selected_attribute_matches(["merge"]);

    let three_way_paths = collect_three_way_paths(&our_changes, &their_changes);

    for path in three_way_paths {
        let entry = attr_stack
            .at_entry(
                path.as_bstr(),
                Some(EntryKind::Blob.into()),
                &mem_repo.objects,
            )
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        entry.matching_attributes(&mut attr_out);
        let merge_attr = attr_out.iter_selected().next();
        let chosen_external: Option<String> = match merge_attr.map(|m| m.assignment.state) {
            // Boolean `merge` or `-merge` ALWAYS selects native builtin, NEVER external driver!
            Some(attrs::StateRef::Set) | Some(attrs::StateRef::Unset) => None,
            // Explicit `merge=<name>` selects external driver if `merge.<name>.driver` is configured
            // (even if `<name>` is `text`, `binary`, or `union`!).
            Some(attrs::StateRef::Value(v)) => {
                let name = v.as_bstr().to_str_lossy().into_owned();
                external_drivers.contains(&name).then_some(name)
            }
            // Unspecified: uses `merge.default` if configured as an external driver.
            Some(attrs::StateRef::Unspecified) | None => default_driver
                .filter(|d| external_drivers.contains(*d))
                .map(ToOwned::to_owned),
        };
        if let Some(driver) = chosen_external {
            return Err(SparseMergeError::ExternalMergeDriver {
                path: path.to_str_lossy().into_owned(),
                driver,
            });
        }
    }
    Ok(())
}

fn collect_tree_changes_with_renames(
    repo: &gix::Repository,
    from: &gix::Tree<'_>,
    to: &gix::Tree<'_>,
    rewrites: Option<gix::diff::Rewrites>,
) -> Result<TreeSideChanges, SparseMergeError> {
    let mut changes = TreeSideChanges::default();
    let diff_opts = gix::diff::Options::default().with_rewrites(rewrites);
    let mut diff_platform = repo
        .diff_tree_to_tree(Some(from), Some(to), Some(diff_opts))
        .map_err(|e| SparseMergeError::Other(e.to_string()))?;
    for change in diff_platform.drain(..) {
        changes.record_change(change);
    }
    Ok(changes)
}
