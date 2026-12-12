use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use gix::attrs;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::filter::plumbing as gix_filter;
use gix::index::entry::{Flags, Mode, Stat};
use gix::merge::blob::builtin_driver::text::Labels;
use gix::merge::plumbing as gix_merge;
use gix::objs::tree::EntryKind;
use gix::prelude::Write as ObjWrite;
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{ConfigRecord, OpenedRepository, parse_git_bool};
use crate::safe_fs::{
    DirCleanliness, MAX_CONFIG_BYTES, SafeFsError, WorktreeEntryKind, check_no_symlinked_parents,
    ensure_worktree_empty_dir, inspect_worktree_entry, open_regular_truncate,
    read_bounded_regular_file, remove_worktree_empty_dir, remove_worktree_empty_dir_tree,
    remove_worktree_entry, validate_worktree_rel_path, write_worktree_file, write_worktree_symlink,
};
use crate::transactions::validate_index_format_file;
use crate::worktrees::{configured_external_filters, safe_filter_options_from_records};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SparseMergeError {
    Conflict,
    MultipleMergeBases,
    ExternalMergeDriver { path: String, driver: String },
    ExternalFilter { path: String, driver: String },
    StagedConflict(String),
    DirtyWorktree(String),
    Other(String),
}

impl std::fmt::Display for SparseMergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SparseMergeError::Conflict => f.write_str("merge conflicts"),
            SparseMergeError::MultipleMergeBases => {
                f.write_str("cannot merge commits with multiple merge bases (criss-cross history)")
            }
            SparseMergeError::ExternalMergeDriver { path, driver } => write!(
                f,
                "path '{path}' requires external merge driver '{driver}'; tasks does not execute external drivers (no text fallback)"
            ),
            SparseMergeError::ExternalFilter { path, driver } => write!(
                f,
                "path '{path}' requires external filter '{driver}'; tasks does not execute external filters"
            ),
            SparseMergeError::StagedConflict(p) => {
                write!(f, "merge would overwrite staged changes at \"{p}\"")
            }
            SparseMergeError::DirtyWorktree(msg) => f.write_str(msg),
            SparseMergeError::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SparseMergeError {}

#[derive(Debug, Clone)]
struct EntrySnap {
    stat: Stat,
    id: gix::ObjectId,
    mode: Mode,
    flags: Flags,
}

#[derive(Debug, Clone)]
struct SparsePolicy {
    enabled: bool,
    cone: bool,
    ignore_case: bool,
    patterns: Vec<u8>,
    source_path: std::path::PathBuf,
}

fn read_sparse_policy(opened: &OpenedRepository) -> Result<SparsePolicy, SparseMergeError> {
    let enabled = last_bool(&opened.effective_records, "core.sparsecheckout", false)
        .map_err(SparseMergeError::Other)?;
    let ignore_case = last_bool(&opened.effective_records, "core.ignorecase", false)
        .map_err(SparseMergeError::Other)?;
    let cone = last_bool(&opened.effective_records, "core.sparsecheckoutcone", false)
        .map_err(SparseMergeError::Other)?;
    let source_path = opened.git_dir.join("info").join("sparse-checkout");
    if !enabled {
        return Ok(SparsePolicy {
            enabled: false,
            cone,
            ignore_case,
            patterns: Vec::new(),
            source_path,
        });
    }
    // Strictly per-worktree `git_dir/info/sparse-checkout`, O_NOFOLLOW | O_NONBLOCK.
    // Never falls back to `common_dir/info/sparse-checkout`.
    match read_bounded_regular_file(&source_path, true, MAX_CONFIG_BYTES) {
        Ok((patterns, _)) => Ok(SparsePolicy {
            enabled: true,
            cone,
            ignore_case,
            patterns,
            source_path,
        }),
        Err(SafeFsError::NotRegularFile) => Err(SparseMergeError::Other(
            "sparse-checkout patterns must be a regular file".to_string(),
        )),
        Err(e) => Err(SparseMergeError::Other(format!(
            "read sparse-checkout patterns: {e}"
        ))),
    }
}

fn last_bool(records: &[ConfigRecord], key: &str, fallback: bool) -> Result<bool, String> {
    let mut val = fallback;
    for rec in records {
        if rec.key == key {
            val = parse_git_bool(rec.value.as_deref())?;
        }
    }
    Ok(val)
}

fn last_string(records: &[ConfigRecord], key: &str) -> Option<String> {
    let mut out = None;
    for rec in records {
        if rec.key == key {
            out = rec.value.clone();
        }
    }
    out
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

fn index_to_map(index: &gix::index::State) -> BTreeMap<BString, EntrySnap> {
    let mut map = BTreeMap::new();
    for entry in index.entries() {
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            continue;
        }
        let path = entry.path(index).to_owned();
        map.insert(
            path,
            EntrySnap {
                stat: entry.stat,
                id: entry.id,
                mode: entry.mode,
                flags: entry.flags,
            },
        );
    }
    map
}

fn index_has_conflicts(index: &gix::index::State) -> bool {
    index
        .entries()
        .iter()
        .any(|e| e.stage() != gix::index::entry::Stage::Unconflicted)
}

/// Evaluate sparse inclusion for every path in `after_index` using `gix_worktree::sparse::apply_patterns`.
fn compute_omitted_paths(
    policy: &SparsePolicy,
    after_index: &gix::index::State,
) -> Result<HashSet<BString>, SparseMergeError> {
    if !policy.enabled {
        return Ok(HashSet::new());
    }
    let mut probe = gix::index::State::new(after_index.object_hash());
    for entry in after_index.entries() {
        let path = entry.path(after_index);
        probe.dangerously_push_entry(Stat::default(), entry.id, Flags::empty(), entry.mode, path);
    }
    probe.sort_entries();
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
    let mut omitted = HashSet::new();
    for entry in probe.entries() {
        if entry.flags.contains(Flags::SKIP_WORKTREE) {
            omitted.insert(entry.path(&probe).to_owned());
        }
    }
    Ok(omitted)
}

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
            MergeTreeIds {
                base: base_tree_id,
                ours: our_tree_id,
                theirs: their_tree_id,
            },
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

    // Check staged conflicts BEFORE reporting merge conflicts (matches Go ordering).
    let before_index = mem_repo
        .index_from_tree(&our_tree_id)
        .map_err(|e| SparseMergeError::Other(format!("read baseline tree: {e}")))?;

    if outcome.has_unresolved_conflicts(gix_merge::tree::TreatAsUnresolved::git()) {
        // Still check if current index has staged conflicts vs baseline first.
        let before = index_to_map(&before_index);
        let current = index_to_map(&current_index);
        check_staged_vs_baseline(&before, &current, None)?;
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
    let after_index = mem_repo
        .index_from_tree(&merged_tree_id)
        .map_err(|e| SparseMergeError::Other(format!("build merged index: {e}")))?;

    // 3. Plan sparse merge (exact-case diff, staged check, dirty worktree check,
    //    external filter & working-tree-encoding validation ONLY on selected files!).
    let plan = plan_sparse_transition(
        opened,
        &mem_repo,
        workdir,
        &before_index,
        &after_index,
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
    apply_sparse_plan(opened, workdir, &after_index, &current_index, &plan)?;

    Ok(merged_tree_id)
}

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
    let before_index = opened
        .repo
        .index_from_tree(&base_tree_id)
        .map_err(|e| SparseMergeError::Other(format!("read baseline tree: {e}")))?;
    let after_index = opened
        .repo
        .index_from_tree(&target_tree_id)
        .map_err(|e| SparseMergeError::Other(format!("read target tree: {e}")))?;

    let plan = plan_sparse_transition(
        opened,
        &opened.repo,
        workdir,
        &before_index,
        &after_index,
        &current_index,
        false,
    )?;
    apply_sparse_plan(opened, workdir, &after_index, &current_index, &plan)
}

#[derive(Debug, Clone, Copy)]
struct MergeTreeIds {
    base: gix::ObjectId,
    ours: gix::ObjectId,
    theirs: gix::ObjectId,
}

#[derive(Debug, Default)]
struct TreeSideChanges {
    /// Changes to paths present in the base tree (`Modification` or non-copy
    /// `Rewrite`): `source_location -> (dest_location, blob_id)`.
    base_changes: HashMap<BString, (BString, gix::ObjectId)>,
    /// Newly added paths (including copy rewrites, which `gix_merge::tree`
    /// treats as additions): `location -> blob_id`.
    additions: HashMap<BString, gix::ObjectId>,
}

impl TreeSideChanges {
    fn record_change(&mut self, change: gix::object::tree::diff::ChangeDetached) {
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

fn collect_three_way_paths(
    our_changes: &TreeSideChanges,
    their_changes: &TreeSideChanges,
) -> BTreeSet<BString> {
    let mut three_way_paths: BTreeSet<BString> = BTreeSet::new();

    // Match changes originating from the same base path (modifications and renames).
    for (src, (ours_dest, ours_id)) in &our_changes.base_changes {
        if let Some((theirs_dest, theirs_id)) = their_changes.base_changes.get(src) {
            if ours_id != theirs_id {
                // Attribute path follows the rename destination (matching Git/libgit2).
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

#[derive(Debug)]
struct SparseUpdate {
    path: BString,
    omitted: bool,
    has_next: bool,
}

#[derive(Debug)]
struct SparsePlan {
    updates: Vec<SparseUpdate>,
    selected: Vec<BString>,
    replace_dirs: Vec<BString>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreePathState {
    Absent,
    Present,
    CleanDirToReplace,
}

fn check_staged_vs_baseline(
    before: &BTreeMap<BString, EntrySnap>,
    current: &BTreeMap<BString, EntrySnap>,
    after_map: Option<&BTreeMap<BString, EntrySnap>>,
) -> Result<(), SparseMergeError> {
    let mut all_paths: BTreeSet<&BStr> = BTreeSet::new();
    for p in before.keys() {
        all_paths.insert(p.as_bstr());
    }
    for p in current.keys() {
        all_paths.insert(p.as_bstr());
    }
    for path in all_paths {
        let b = before.get(path);
        let c = current.get(path);
        let staged_differs = match (b, c) {
            (Some(b), Some(c)) => b.id != c.id || b.mode != c.mode,
            (None, None) => false,
            _ => true,
        };
        if !staged_differs {
            continue;
        }
        if let Some(after) = after_map {
            let a = after.get(path);
            let equals_after = match (a, c) {
                (Some(a), Some(c)) => a.id == c.id && a.mode == c.mode,
                (None, None) => true,
                _ => false,
            };
            if equals_after {
                continue;
            }
        }
        return Err(SparseMergeError::StagedConflict(
            path.to_str_lossy().into_owned(),
        ));
    }
    Ok(())
}

fn plan_sparse_transition(
    opened: &OpenedRepository,
    eval_repo: &gix::Repository,
    workdir: &Path,
    before_index: &gix::index::State,
    after_index: &gix::index::State,
    current_index: &gix::index::State,
    is_merge: bool,
) -> Result<SparsePlan, SparseMergeError> {
    let policy = read_sparse_policy(opened)?;
    let before = index_to_map(before_index);
    let after = index_to_map(after_index);
    let current = index_to_map(current_index);

    if is_merge {
        check_staged_vs_baseline(&before, &current, Some(&after))?;
    }

    let omitted_in_after = compute_omitted_paths(&policy, after_index)?;
    let filemode = last_bool(&opened.effective_records, "core.filemode", true)
        .map_err(SparseMergeError::Other)?;
    let symlinks = last_bool(&opened.effective_records, "core.symlinks", true)
        .map_err(SparseMergeError::Other)?;
    let external_filters = configured_external_filters(&opened.effective_records);
    let filter_opts = safe_filter_options_from_records(&opened.effective_records)
        .map_err(SparseMergeError::Other)?;

    // Build attribute stack for current index (clean checks) and after index (smudge checks).
    let mut cur_attr_stack = eval_repo
        .attributes_only(current_index, AttrSource::IdMapping)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?
        .detach();
    let mut after_attr_stack = eval_repo
        .attributes_only(after_index, AttrSource::IdMapping)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?
        .detach();
    let mut pipeline =
        gix_filter::Pipeline::new(Default::default(), eval_repo.object_hash(), filter_opts);

    // Build removed-path case-insensitive alias table for case-only renames.
    let mut removed_by_lower: HashMap<String, Vec<(BString, EntrySnap)>> = HashMap::new();
    for (p, snap) in &current {
        if !after.contains_key(p) {
            removed_by_lower
                .entry(p.to_str_lossy().to_lowercase())
                .or_default()
                .push((p.clone(), snap.clone()));
        }
    }

    let mut all_paths: BTreeSet<BString> = BTreeSet::new();
    for p in before.keys().chain(after.keys()).chain(current.keys()) {
        all_paths.insert(p.clone());
    }

    let mut plan = SparsePlan {
        updates: Vec::new(),
        selected: Vec::new(),
        replace_dirs: Vec::new(),
    };
    let mut smudge_paths: Vec<(BString, gix::ObjectId)> = Vec::new();

    // Pass 1 (in-memory only): identify all changed/transitioning paths,
    // validate repository-relative path syntax, and check staged conflicts.
    for path in all_paths {
        let b = before.get(&path);
        let a = after.get(&path);
        let c = current.get(&path);

        let was_omitted = c.is_some_and(|e| e.flags.contains(Flags::SKIP_WORKTREE));
        let omitted = if policy.enabled {
            omitted_in_after.contains(&path)
        } else {
            was_omitted
        };
        let changed = match (b, a) {
            (Some(b), Some(a)) => b.id != a.id || b.mode != a.mode,
            (None, None) => false,
            _ => true,
        };
        let transition = a.is_some() && omitted != was_omitted;
        if !changed && !transition {
            continue;
        }
        validate_worktree_rel_path(path.as_bytes()).map_err(SparseMergeError::Other)?;

        // Check staged conflict on changed/transitioning paths for checkout too.
        let staged_conflict = match (b, c) {
            (Some(b), Some(c)) => b.id != c.id || b.mode != c.mode,
            (None, None) => false,
            _ => true,
        } && match (a, c) {
            (Some(a), Some(c)) => a.id != c.id || a.mode != c.mode,
            (None, None) => false,
            _ => true,
        };
        if staged_conflict {
            return Err(SparseMergeError::StagedConflict(
                path.to_str_lossy().into_owned(),
            ));
        }

        plan.updates.push(SparseUpdate {
            path,
            omitted,
            has_next: a.is_some(),
        });
    }

    // Refuse symlinked (or non-directory) parent components for any planned
    // filesystem operation unless that exact prefix is a tracked entry
    // scheduled for deletion in step 1. Run this BEFORE
    // `check_worktree_path_clean` touches disk so symlinked parents inside the
    // worktree are never traversed or read.
    let scheduled_deletes: HashSet<&[u8]> = plan
        .updates
        .iter()
        .filter(|u| (u.omitted || !u.has_next) && current.contains_key(&u.path))
        .map(|u| u.path.as_bytes())
        .collect();
    for u in &plan.updates {
        check_no_symlinked_parents(workdir, u.path.as_bytes(), &scheduled_deletes)
            .map_err(SparseMergeError::Other)?;
    }

    // Pass 2: inspect worktree paths via directory-FD-anchored `*at` calls
    // (preventing parent-symlink TOCTOU between preflight and reads).
    for u in &plan.updates {
        let a = after.get(&u.path);
        let c = current.get(&u.path);
        let state = check_worktree_path_clean(
            eval_repo,
            workdir,
            u.path.as_bstr(),
            c,
            u.has_next,
            filemode,
            symlinks,
            &scheduled_deletes,
            &removed_by_lower,
            &external_filters,
            &mut cur_attr_stack,
            &mut pipeline,
        )?;
        let present = state == WorktreePathState::Present;

        if !u.omitted || present {
            plan.selected.push(u.path.clone());
        }
        if state == WorktreePathState::CleanDirToReplace && !u.omitted && u.has_next {
            plan.replace_dirs.push(u.path.clone());
        }
        if !u.omitted {
            if let Some(next_entry) = a {
                if next_entry.mode == Mode::FILE || next_entry.mode == Mode::FILE_EXECUTABLE {
                    smudge_paths.push((u.path.clone(), next_entry.id));
                }
            }
        }
    }

    // Validate smudge filters and working-tree-encoding ONLY on non-omitted regular files!
    // Omitted files with unknown encodings MUST NOT block checkout/merge!
    let mut attr_out = after_attr_stack.selected_attribute_matches(["filter"]);
    for (path, blob_id) in smudge_paths {
        let entry = after_attr_stack
            .at_entry(
                path.as_bstr(),
                Some(EntryKind::Blob.into()),
                &eval_repo.objects,
            )
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        entry.matching_attributes(&mut attr_out);
        if let Some(m) = attr_out.iter_selected().next() {
            if let attrs::StateRef::Value(v) = m.assignment.state {
                let driver = v.as_bstr().to_str_lossy();
                if let Some(ops) = external_filters.get(driver.as_ref()) {
                    if ops.contains("smudge") || ops.contains("process") {
                        return Err(SparseMergeError::ExternalFilter {
                            path: path.to_str_lossy().into_owned(),
                            driver: driver.into_owned(),
                        });
                    }
                }
            }
        }
        let blob = eval_repo
            .find_blob(blob_id)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        let converted = pipeline
            .convert_to_worktree(
                &blob.data,
                path.as_bstr(),
                &mut |p, out| {
                    if let Ok(e) = after_attr_stack.at_entry(
                        p,
                        Some(EntryKind::Blob.into()),
                        &eval_repo.objects,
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

    Ok(plan)
}

#[allow(clippy::too_many_arguments)]
fn check_worktree_path_clean(
    eval_repo: &gix::Repository,
    workdir: &Path,
    path: &BStr,
    current_entry: Option<&EntrySnap>,
    has_next: bool,
    filemode: bool,
    symlinks: bool,
    scheduled_deletes: &HashSet<&[u8]>,
    removed_by_lower: &HashMap<String, Vec<(BString, EntrySnap)>>,
    external_filters: &HashMap<String, HashSet<String>>,
    attr_stack: &mut gix::worktree::Stack,
    pipeline: &mut gix_filter::Pipeline,
) -> Result<WorktreePathState, SparseMergeError> {
    let Some(leaf) = inspect_worktree_entry(workdir, path.as_bytes(), scheduled_deletes)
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
                .check_dir_only_scheduled_deletes(path.as_bytes(), scheduled_deletes)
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
            let lower = path.to_str_lossy().to_lowercase();
            if let Some(cands) = removed_by_lower.get(&lower) {
                for (cand_path, cand_snap) in cands {
                    if cand_path.as_bstr() == path {
                        continue;
                    }
                    if let Ok(Some(cand_leaf)) =
                        inspect_worktree_entry(workdir, cand_path.as_bytes(), scheduled_deletes)
                    {
                        let cand_stat = cand_leaf.stat();
                        if cand_stat.dev == stat.dev && cand_stat.ino == stat.ino {
                            return check_worktree_path_clean(
                                eval_repo,
                                workdir,
                                cand_path.as_bstr(),
                                Some(cand_snap),
                                false,
                                filemode,
                                symlinks,
                                scheduled_deletes,
                                removed_by_lower,
                                external_filters,
                                attr_stack,
                                pipeline,
                            );
                        }
                    }
                }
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
            eval_repo.object_hash(),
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

    if entry.mode == Mode::SYMLINK && !symlinks && stat.kind == WorktreeEntryKind::File {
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
        let id = gix::objs::compute_hash(eval_repo.object_hash(), gix::objs::Kind::Blob, &raw)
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
        // Refuse external clean/process filters on this path.
        let mut attr_out = attr_stack.selected_attribute_matches(["filter"]);
        let platform = attr_stack
            .at_entry(path, Some(EntryKind::Blob.into()), &eval_repo.objects)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        platform.matching_attributes(&mut attr_out);
        if let Some(m) = attr_out.iter_selected().next() {
            if let attrs::StateRef::Value(v) = m.assignment.state {
                let driver = v.as_bstr().to_str_lossy();
                if let Some(ops) = external_filters.get(driver.as_ref()) {
                    if ops.contains("clean") || ops.contains("process") {
                        return Err(SparseMergeError::ExternalFilter {
                            path: path.to_str_lossy().into_owned(),
                            driver: driver.into_owned(),
                        });
                    }
                }
            }
        }

        // Single-open parent-FD-anchored O_NOFOLLOW | O_NONBLOCK read!
        let (mut file, opened_meta) = leaf.open_regular_file().map_err(|e| match e {
            SafeFsError::NotRegularFile => SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite changed file type at \"{}\"",
                path
            )),
            other => SparseMergeError::Other(other.to_string()),
        })?;
        if filemode && ((opened_meta.mode() & 0o111 != 0) != (entry.mode == Mode::FILE_EXECUTABLE))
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
        let outcome = pipeline
            .convert_to_git(
                std::io::Cursor::new(raw.as_slice()),
                rel_os.as_ref(),
                &mut |p, out| {
                    if let Ok(e) =
                        attr_stack.at_entry(p, Some(EntryKind::Blob.into()), &eval_repo.objects)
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
        let id = gix::objs::compute_hash(eval_repo.object_hash(), gix::objs::Kind::Blob, &cleaned)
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

fn apply_sparse_plan(
    opened: &OpenedRepository,
    workdir: &Path,
    after_index: &gix::index::State,
    current_index: &gix::index::State,
    plan: &SparsePlan,
) -> Result<(), SparseMergeError> {
    validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())
        .map_err(SparseMergeError::Other)?;
    let after_map = index_to_map(after_index);
    let filemode = last_bool(&opened.effective_records, "core.filemode", true)
        .map_err(SparseMergeError::Other)?;
    let symlinks = last_bool(&opened.effective_records, "core.symlinks", true)
        .map_err(SparseMergeError::Other)?;
    let filter_opts = safe_filter_options_from_records(&opened.effective_records)
        .map_err(SparseMergeError::Other)?;
    let mut attr_stack = opened
        .repo
        .attributes_only(after_index, AttrSource::IdMapping)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?
        .detach();
    let mut pipeline =
        gix_filter::Pipeline::new(Default::default(), opened.repo.object_hash(), filter_opts);

    // 1. Delete removed or newly contracted files BEFORE writing new/case-renamed files!
    let omitted_set: HashSet<&BStr> = plan
        .updates
        .iter()
        .filter(|u| u.omitted || !u.has_next)
        .map(|u| u.path.as_bstr())
        .collect();
    for path in &plan.selected {
        if omitted_set.contains(path.as_bstr()) {
            let removed =
                remove_worktree_entry(workdir, path.as_bytes()).map_err(SparseMergeError::Other)?;
            if removed {
                prune_empty_parents(workdir, path.as_bytes());
            }
        }
    }

    // 1b. Clear any remaining empty directory trees at paths transitioning from
    //     a directory to a file, symlink, or submodule (for example, nested
    //     empty subdirectories or directories left behind when deleted tracked
    //     files were already absent from disk).
    for dir_path in &plan.replace_dirs {
        remove_worktree_empty_dir_tree(workdir, dir_path.as_bytes())
            .map_err(SparseMergeError::Other)?;
    }

    // 2. Write selected (non-omitted) target files to worktree!
    let mut buf = Vec::new();
    for path in &plan.selected {
        if omitted_set.contains(path.as_bstr()) {
            continue;
        }
        let Some(target) = after_map.get(path) else {
            continue;
        };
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

    // 3. Build and write updated exact-case index preserving ASSUME_VALID, SKIP_WORKTREE,
    //    and untouched EntrySnap Stat metadata!
    let mut updated_map = index_to_map(current_index);
    for u in &plan.updates {
        if !u.has_next {
            updated_map.remove(&u.path);
        }
    }
    for u in &plan.updates {
        if let Some(next_entry) = after_map.get(&u.path) {
            let mut flags = Flags::empty();
            if u.omitted {
                flags |= Flags::SKIP_WORKTREE | Flags::EXTENDED;
            }
            updated_map.insert(
                u.path.clone(),
                EntrySnap {
                    stat: Stat::default(),
                    id: next_entry.id,
                    mode: next_entry.mode,
                    flags,
                },
            );
        }
    }

    let mut next_state = gix::index::State::new(opened.repo.object_hash());
    for (path, snap) in updated_map {
        next_state.dangerously_push_entry(
            snap.stat,
            snap.id,
            snap.flags,
            snap.mode,
            path.as_bstr(),
        );
    }
    next_state.sort_entries();
    let index_path = opened.git_dir.join("index");
    let mut index_file = gix::index::File::from_state(next_state, index_path);
    index_file
        .write(Default::default(), Default::default())
        .map_err(|e| SparseMergeError::Other(format!("write sparse index: {e}")))?;
    Ok(())
}

fn prune_empty_parents(root: &Path, rel_path: &[u8]) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn prune_empty_parents_prunes_empty_dirs_and_never_traverses_symlinks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(outside.join("b")).unwrap();

        // 1. Prunes nested empty parent directories up to (but not including) root.
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        prune_empty_parents(&root, b"a/b/c/file.txt");
        assert!(root.is_dir());
        assert!(!root.join("a").exists());

        // 2. Stops at non-empty ancestor directory.
        fs::create_dir_all(root.join("keep/sub/deep")).unwrap();
        fs::write(root.join("keep/stay.txt"), b"stay").unwrap();
        prune_empty_parents(&root, b"keep/sub/deep/removed.txt");
        assert!(!root.join("keep/sub").exists());
        assert!(root.join("keep/stay.txt").is_file());

        // 3. Swapped ancestor symlink: refuses to traverse `a` and leaves outside/b intact.
        symlink(&outside, root.join("a")).unwrap();
        prune_empty_parents(&root, b"a/b/removed.txt");
        assert!(outside.join("b").is_dir());
        assert!(
            fs::symlink_metadata(root.join("a"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // 4. Swapped leaf parent symlink: refuses AT_REMOVEDIR on symlink without
        //    unlinking the symlink or removing the target directory.
        fs::create_dir_all(root.join("real")).unwrap();
        symlink(outside.join("b"), root.join("real/sym")).unwrap();
        prune_empty_parents(&root, b"real/sym/removed.txt");
        assert!(outside.join("b").is_dir());
        assert!(
            fs::symlink_metadata(root.join("real/sym"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(root.join("real").is_dir());
    }

    #[test]
    fn collect_three_way_paths_preserves_simultaneous_rename_and_addition() {
        use gix::object::tree::diff::ChangeDetached;
        use gix::objs::tree::EntryMode;

        let blob_mode = EntryMode::from(EntryKind::Blob);
        let id = |byte: u8| {
            let mut bytes = [0u8; 20];
            bytes[19] = byte;
            gix::ObjectId::Sha1(bytes)
        };

        let make_rename = || ChangeDetached::Rewrite {
            source_location: BString::from("a"),
            source_entry_mode: blob_mode,
            source_relation: None,
            source_id: id(1),
            entry_mode: blob_mode,
            id: id(2),
            location: BString::from("b"),
            relation: None,
            similarity: None,
            copy: false,
        };
        let make_add_a = || ChangeDetached::Addition {
            location: BString::from("a"),
            relation: None,
            entry_mode: blob_mode,
            id: id(3),
        };
        let make_mod_a = |oid: gix::ObjectId| ChangeDetached::Modification {
            location: BString::from("a"),
            previous_entry_mode: blob_mode,
            previous_id: id(1),
            entry_mode: blob_mode,
            id: oid,
        };

        // 1. Simultaneous rename `a -> b` + add `a` in EITHER emission order
        //    preserves both `a` and `b` when the other side modifies `a`.
        for reverse in [false, true] {
            let mut ours = TreeSideChanges::default();
            ours.record_change(make_mod_a(id(4)));

            let mut theirs = TreeSideChanges::default();
            if reverse {
                theirs.record_change(make_add_a());
                theirs.record_change(make_rename());
            } else {
                theirs.record_change(make_rename());
                theirs.record_change(make_add_a());
            }

            let paths = collect_three_way_paths(&ours, &theirs);
            assert_eq!(
                paths,
                BTreeSet::from([BString::from("a"), BString::from("b")]),
                "reverse={reverse}: both renamed dest `b` and added `a` must be checked"
            );
        }

        // 2. Copy rewrite `a -> b` (`copy: true`) alongside `Modification("a")`
        //    preserves both `a` (base modification) and `b` (addition) regardless
        //    of emission order.
        for reverse in [false, true] {
            let mut ours = TreeSideChanges::default();
            ours.record_change(make_mod_a(id(4)));
            ours.record_change(ChangeDetached::Addition {
                location: BString::from("b"),
                relation: None,
                entry_mode: blob_mode,
                id: id(5),
            });

            let mut theirs = TreeSideChanges::default();
            let copy_b = ChangeDetached::Rewrite {
                source_location: BString::from("a"),
                source_entry_mode: blob_mode,
                source_relation: None,
                source_id: id(1),
                entry_mode: blob_mode,
                id: id(6),
                location: BString::from("b"),
                relation: None,
                similarity: None,
                copy: true,
            };
            let mod_a = make_mod_a(id(7));
            if reverse {
                theirs.record_change(mod_a);
                theirs.record_change(copy_b);
            } else {
                theirs.record_change(copy_b);
                theirs.record_change(mod_a);
            }

            let paths = collect_three_way_paths(&ours, &theirs);
            assert_eq!(
                paths,
                BTreeSet::from([BString::from("a"), BString::from("b")]),
                "reverse={reverse}: copy rewrite must not collide with modification of source `a`"
            );
        }

        // 3. Rename/rename (1-to-2) checks both rename destinations.
        let mut ours = TreeSideChanges::default();
        ours.record_change(make_rename());
        let mut theirs = TreeSideChanges::default();
        theirs.record_change(ChangeDetached::Rewrite {
            source_location: BString::from("a"),
            source_entry_mode: blob_mode,
            source_relation: None,
            source_id: id(1),
            entry_mode: blob_mode,
            id: id(8),
            location: BString::from("c"),
            relation: None,
            similarity: None,
            copy: false,
        });
        assert_eq!(
            collect_three_way_paths(&ours, &theirs),
            BTreeSet::from([BString::from("b"), BString::from("c")])
        );
    }
}
