use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use gix::attrs;
use gix::bstr::ByteSlice;
use gix::filter::plumbing as gix_filter;
use gix::index::entry::Flags as IndexFlags;
use gix::objs::tree::EntryKind;
use gix::objs::{Commit, TreeRefIter};
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{
    ConfigRecord, DiscoveryEnv, OpenedRepository, prospective_worktree_config_with_rules,
    repo_with_effective_config,
};
use crate::info_rules::{ValidatedInfoRules, build_attributes_stack};
use crate::inspect::{
    read_head, reference_exact, require_idle, status_and_index_audit_mandatory_untracked,
};
use crate::safe_fs::{
    FileIdentity, WorktreeDurableBatch, create_private_temp_dir, install_worktree_alias_rename,
    preflight_worktree_durable_create_only, preflight_worktree_path_ancestors,
    validate_worktree_rel_path,
};
use crate::signing::{parse_signing_policy, sign_payload};
use crate::transactions::{
    RefTransaction, SignatureEnv, TreeEdit, branch_signatures, commit_buffer, edit_tree,
    evaluate_branch_config, validate_index_format_file, write_signed_commit,
};
use crate::worktrees::{
    ActorSignature, configured_external_filters, safe_filter_options_from_records,
};

use super::bootstrap::{ValidatedCheckout, validate_checkout_state};
use super::scan::BatchTicketReader;
use super::{
    BRANCH, TaskStore, format_id, in_ticket_location, parse_decimal_number, parse_ticket_base_raw,
};

pub(super) struct UpsertItem<'a> {
    pub(super) path: &'a str,
    pub(super) bytes: &'a [u8],
    pub(super) mode: u32,
    pub(super) blob_id: Option<gix::ObjectId>,
    pub(super) create_only: bool,
}

pub(super) struct RenameCheck<'a> {
    pub(super) number: usize,
    pub(super) source: &'a str,
    pub(super) destination: &'a str,
}

pub(super) struct CommitSpec<'a> {
    pub(super) upserts: Vec<UpsertItem<'a>>,
    pub(super) deletes: Vec<&'a str>,
    pub(super) message: &'a str,
    pub(super) require_exact_head: bool,
    pub(super) bootstrap_checkout: bool,
    pub(super) rename: Option<RenameCheck<'a>>,
    pub(super) moves: Vec<(usize, String, String, bool)>,
}

impl<'a> TaskStore<'a> {
    pub(super) fn commit_spec_locked(
        &mut self,
        spec: CommitSpec<'_>,
        sig_env: &SignatureEnv,
    ) -> Result<gix::ObjectId, String> {
        self.commit_spec_locked_with_checkout(spec, None, sig_env)
    }

    pub(super) fn commit_spec_locked_with_checkout(
        &mut self,
        mut spec: CommitSpec<'_>,
        prevalidated_wt: Option<Box<OpenedRepository>>,
        sig_env: &SignatureEnv,
    ) -> Result<gix::ObjectId, String> {
        // 1. Validate all literal paths and regular-file modes before touching anything.
        for u in &spec.upserts {
            validate_worktree_rel_path(u.path.as_bytes())?;
            upsert_index_mode(u.mode, u.path)?;
        }
        for &del in &spec.deletes {
            validate_worktree_rel_path(del.as_bytes())?;
        }

        // 2. Re-read fresh head under the metadata lock.
        let mut tree_cache = TreeLookupCache::new(self.opened);
        let cur_head = reference_exact(self.opened, BRANCH)?
            .id
            .ok_or_else(|| "refs/heads/tasks is symbolic".to_string())?;
        if cur_head != self.head_id {
            if spec.require_exact_head {
                return Err("tasks ref differs from caller expectation".to_string());
            }
            let old_tree = self
                .opened
                .repo
                .find_commit(self.head_id)
                .map_err(|e| format!("read previous tasks head: {e}"))?
                .tree_id()
                .map_err(|e| format!("read previous tasks tree: {e}"))?
                .detach();
            let cur_tree = self
                .opened
                .repo
                .find_commit(cur_head)
                .map_err(|e| format!("read current tasks head: {e}"))?
                .tree_id()
                .map_err(|e| format!("read current tasks tree: {e}"))?
                .detach();
            for rel in spec
                .upserts
                .iter()
                .map(|u| u.path)
                .chain(spec.deletes.iter().copied())
            {
                let prev_entry = tree_cache.lookup(old_tree, rel)?;
                let cur_entry = tree_cache.lookup(cur_tree, rel)?;
                if prev_entry != cur_entry {
                    return Err(format!(
                        "refs/heads/tasks modified {rel:?} concurrently; retry"
                    ));
                }
            }
        }

        // 3. Validate registration, repository identity, and expected head under
        //    the metadata lock for both cached checkout states before selecting
        //    ticket data or planning a mirror. Reuse a handle already validated
        //    under this lock rather than reopening an unchecked path.
        let validated_wt = match prevalidated_wt {
            Some(wt) => {
                let wt_head = read_head(&wt)?;
                let Some(wt_head_id) = wt_head.id else {
                    return Err(format!(
                        "{} must have the committed tasks branch checked out; preserve its edits before switching branches",
                        self.worktree_path.display()
                    ));
                };
                if wt_head.branch.as_deref() != Some(BRANCH) {
                    return Err(format!(
                        "{} must have the committed tasks branch checked out; preserve its edits before switching branches",
                        self.worktree_path.display()
                    ));
                }
                if wt_head_id != cur_head {
                    return Err("tasks ref differs from caller expectation".to_string());
                }
                self.checked_out = true;
                Some(wt)
            }
            None => match validate_checkout_state(self.opened, self.env, &self.worktree_path)? {
                ValidatedCheckout::CheckedOut { wt, head_id } => {
                    if head_id != cur_head {
                        return Err("tasks ref differs from caller expectation".to_string());
                    }
                    self.checked_out = true;
                    Some(wt)
                }
                ValidatedCheckout::Prospective => {
                    self.checked_out = false;
                    None
                }
            },
        };
        self.head_id = cur_head;

        let base_tree = self
            .opened
            .repo
            .find_commit(cur_head)
            .map_err(|e| format!("read tasks head: {e}"))?
            .tree_id()
            .map_err(|e| format!("read tasks tree: {e}"))?
            .detach();

        // 4. Populate preserved committed blob OID + mode for archive/unarchive moves.
        if !spec.moves.is_empty() {
            for (idx, (_, src, dst, _)) in spec.moves.iter().enumerate() {
                if tree_cache.lookup(base_tree, dst)?.is_some() {
                    return Err(format!(
                        "archive move destination path already committed: {dst}"
                    ));
                }
                let Some((src_mode, src_oid)) = tree_cache.lookup(base_tree, src)? else {
                    return Err(format!("archive source is not committed: {src}"));
                };
                if src_mode != 0o100644 && src_mode != 0o100755 {
                    return Err(format!("task must be a regular file: {src}"));
                }
                if let Some(u) = spec.upserts.get_mut(idx) {
                    u.mode = src_mode;
                    u.blob_id = Some(src_oid);
                }
            }
        }

        // 5. Preflight committed tree parent obstructions and create_only collisions.
        for u in &spec.upserts {
            tree_cache.preflight_parents(base_tree, u.path)?;
            if u.create_only && tree_cache.lookup(base_tree, u.path)?.is_some() {
                return Err(format!("path already committed: {}", u.path));
            }
        }
        if let Some(ref ren) = spec.rename {
            if tree_cache.lookup(base_tree, ren.destination)?.is_some() {
                return Err(format!(
                    "destination path already committed: {}",
                    ren.destination
                ));
            }
        }
        drop(tree_cache);

        // 6. If prospective, validate prospective filter attributes BEFORE bootstrapping
        //    `tasks/` (so a filter refusal never materializes `tasks/`).
        enum CheckoutPlan {
            Prospective(Vec<Vec<u8>>),
            CheckedOut(Box<OpenedRepository>),
        }

        let plan = match validated_wt {
            Some(wt) => CheckoutPlan::CheckedOut(wt),
            None => {
                let (prospective_records, prospective_rules) =
                    prospective_worktree_config_with_rules(
                        self.opened,
                        self.env,
                        "tasks",
                        Some(BRANCH),
                    )?;
                let eval_repo =
                    repo_with_effective_config(&self.opened.repo, &prospective_records, self.env)?;
                let prospective_index = eval_repo
                    .index_from_tree(&base_tree)
                    .map_err(|e| format!("read prospective tasks tree index: {e}"))?;
                let cleaned = validate_mutation_filters(
                    &eval_repo,
                    &prospective_records,
                    &prospective_rules,
                    &prospective_index,
                    AttrSource::IdMapping,
                    &spec.upserts,
                    &spec.deletes,
                    &spec.moves,
                )?;
                if spec.bootstrap_checkout {
                    if spec.upserts.iter().any(|u| u.create_only) {
                        if let Some(parent) = self.worktree_path.parent() {
                            preflight_worktree_durable_create_only(parent, &[b"tasks"])?;
                        }
                    }
                    let wt =
                        Self::ensure_checkout_locked_validated(self.opened, self.env, cur_head)?;
                    self.checked_out = true;
                    CheckoutPlan::CheckedOut(wt)
                } else {
                    CheckoutPlan::Prospective(cleaned)
                }
            }
        };

        // 7. Preflight checked-out `tasks/` worktree (filters, cleanliness, index
        //    obstructions, parent symlinks, APFS rename collisions, move duplicates).
        let mut rename_alias: Option<FileIdentity> = None;
        let (wt_opened, cleaned_blobs) = match plan {
            CheckoutPlan::Prospective(cleaned) => (None, cleaned),
            CheckoutPlan::CheckedOut(wt) => {
                require_idle(&wt, None)?;
                validate_index_format_file(&wt.repo.index_path(), wt.repo.object_hash())?;
                let index = wt
                    .repo
                    .open_index()
                    .map_err(|e| format!("open tasks index: {e}"))?;

                // Evaluate `.gitattributes` filter/encoding rules for ALL touched paths
                // (including newly added upserts not yet in the index!).
                let cleaned = validate_mutation_filters(
                    &wt.repo,
                    &wt.effective_records,
                    &wt.info_rules,
                    &index,
                    AttrSource::WorktreeThenIdMapping,
                    &spec.upserts,
                    &spec.deletes,
                    &spec.moves,
                )?;

                // Refuse safety-hiding index flags on any touched path.
                for rel in spec
                    .upserts
                    .iter()
                    .map(|u| u.path)
                    .chain(spec.deletes.iter().copied())
                {
                    if let Some(entry) = index.entry_by_path(rel.into()) {
                        if entry.stage() != gix::index::entry::Stage::Unconflicted
                            || entry.flags.intersects(
                                IndexFlags::ASSUME_VALID
                                    | IndexFlags::SKIP_WORKTREE
                                    | IndexFlags::INTENT_TO_ADD,
                            )
                        {
                            return Err(format!(
                                "task index flags or conflict hide local state: {rel}"
                            ));
                        }
                    }
                }

                // Single O(M) pass over index entries for obstruction and duplicate-ticket checks.
                let ticket_prefix = if spec.rename.is_some() || !spec.moves.is_empty() {
                    Some(self.config.prefix.as_str())
                } else {
                    None
                };
                let index_preflight = IndexPreflight::build(&index, ticket_prefix);

                // Preflight parent directories on disk (symlink_metadata) + index obstructions
                // BEFORE status scan and BEFORE committing `refs/heads/tasks`.
                let mut checked_parent_dirs: HashSet<&str> = HashSet::new();
                for u in &spec.upserts {
                    if let Some((parent, _)) = u.path.rsplit_once('/') {
                        if checked_parent_dirs.insert(parent) {
                            preflight_worktree_parents(&self.worktree_path, u.path)?;
                        }
                    }
                    if let Some(obs) = index_preflight.find_obstruction(u.path, u.create_only) {
                        return Err(format!("path is obstructed in the task index: {obs}"));
                    }
                    if u.create_only {
                        let full = self.worktree_path.join(u.path);
                        match fs::symlink_metadata(&full) {
                            Ok(_) => {
                                return Err(format!(
                                    "path already exists; preserve it before retrying: {}",
                                    u.path
                                ));
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => return Err(format!("inspect {}: {e}", full.display())),
                        }
                    } else if spec.rename.as_ref().is_none_or(|r| r.destination != u.path) {
                        let full = self.worktree_path.join(u.path);
                        match fs::symlink_metadata(&full) {
                            Ok(meta) => {
                                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                                    return Err(format!(
                                        "path must be a regular file: {}",
                                        full.display()
                                    ));
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => return Err(format!("inspect {}: {e}", full.display())),
                        }
                    }
                }

                // Rename preflight: index duplicates + APFS case-insensitive collision check.
                if let Some(ref ren) = spec.rename {
                    let fresh = self.read_working(ren.number)?;
                    if self.relative_path(&fresh) != ren.source {
                        return Err(format!("{} moved during edit planning; retry", fresh.id()));
                    }
                    index_preflight.check_ticket_duplicates(
                        &self.config.prefix,
                        ren.number,
                        ren.source,
                    )?;
                    if let Some(obs) = index_preflight.find_obstruction(ren.destination, true) {
                        return Err(format!(
                            "destination path is obstructed in the task index: {obs}"
                        ));
                    }
                    let src_full = self.worktree_path.join(ren.source);
                    let src_meta = fs::symlink_metadata(&src_full)
                        .map_err(|e| format!("inspect {}: {e}", src_full.display()))?;
                    if src_meta.file_type().is_symlink() || !src_meta.file_type().is_file() {
                        return Err(format!(
                            "task must be a regular file: {}",
                            src_full.display()
                        ));
                    }
                    let src_id = FileIdentity::from_metadata(&src_meta);
                    let dst_full = self.worktree_path.join(ren.destination);
                    match fs::symlink_metadata(&dst_full) {
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("inspect {}: {e}", dst_full.display())),
                        Ok(dst_meta) => {
                            if FileIdentity::from_metadata(&dst_meta) != src_id {
                                return Err(format!(
                                    "destination path already exists; preserve it before retrying: {}",
                                    ren.destination
                                ));
                            }
                            // Same (dev, ino): distinguish a true filesystem alias (e.g. APFS
                            // case-only rename) from a distinct literal hard link via read_dir.
                            let parent_dir =
                                dst_full.parent().unwrap_or(self.worktree_path.as_path());
                            let src_base = ren.source.rsplit('/').next().unwrap_or(ren.source);
                            let dst_base = ren
                                .destination
                                .rsplit('/')
                                .next()
                                .unwrap_or(ren.destination);
                            let mut found_src = false;
                            let rd = fs::read_dir(parent_dir).map_err(|e| {
                                format!("read directory {}: {e}", parent_dir.display())
                            })?;
                            for item in rd {
                                let item = item.map_err(|e| {
                                    format!("read directory {}: {e}", parent_dir.display())
                                })?;
                                let fname = item.file_name();
                                if fname.as_bytes() == dst_base.as_bytes() {
                                    return Err(format!(
                                        "destination path already exists; preserve it before retrying: {}",
                                        ren.destination
                                    ));
                                }
                                if fname.as_bytes() == src_base.as_bytes() {
                                    found_src = true;
                                }
                            }
                            if !found_src {
                                return Err(format!(
                                    "{} changed during edit planning; retry",
                                    ren.source
                                ));
                            }
                            // If source has multiple hard links (nlink > 1), dst_full could
                            // have resolved via case/Unicode folding to a DIFFERENT hard link
                            // in parent_dir (e.g. `apfs-1 gamma.md`) rather than `src_base`.
                            // Probe whether `src_base` and `dst_base` genuinely alias on this FS.
                            if src_meta.nlink() > 1 {
                                let probe_parent = match (
                                    fs::symlink_metadata(parent_dir),
                                    fs::symlink_metadata(&wt.git_dir),
                                ) {
                                    (Ok(p), Ok(g))
                                        if FileIdentity::from_metadata(&p).dev
                                            == FileIdentity::from_metadata(&g).dev =>
                                    {
                                        wt.git_dir.as_path()
                                    }
                                    _ => parent_dir,
                                };
                                if !filenames_alias_on_fs(probe_parent, src_base, dst_base)? {
                                    return Err(format!(
                                        "destination path already exists; preserve it before retrying: {}",
                                        ren.destination
                                    ));
                                }
                            }
                            rename_alias = Some(src_id);
                        }
                    }
                }

                // Archive/unarchive move preflight: worktree & index duplicate-ticket checks.
                if !spec.moves.is_empty() {
                    let mut reader = BatchTicketReader::new(
                        self,
                        spec.moves.iter().map(|&(number, _, _, _)| number),
                    );
                    for &(number, ref src, _, archive) in &spec.moves {
                        let fresh = reader.read(number)?;
                        if self.relative_path(&fresh) != *src {
                            return Err(format!(
                                "{} moved during archive planning; retry",
                                fresh.id()
                            ));
                        }
                        if fresh.archived == archive {
                            if archive {
                                return Err(format!("{} is already archived", fresh.id()));
                            }
                            return Err(format!("{} is not archived", fresh.id()));
                        }
                        index_preflight.check_ticket_duplicates(
                            &self.config.prefix,
                            number,
                            src,
                        )?;
                    }
                }

                let selected: Vec<&str> = spec
                    .upserts
                    .iter()
                    .map(|u| u.path)
                    .chain(spec.deletes.iter().copied())
                    .collect();
                let (changes, audit) =
                    status_and_index_audit_mandatory_untracked(&wt, false, Some(&selected))?;
                if audit.has_conflicts || !changes.is_empty() {
                    return Err(format!(
                        "tasks worktree {} has uncommitted changes on selected paths; commit or clean them first",
                        self.worktree_path.display()
                    ));
                }
                if rename_alias.is_none() {
                    let create_only_paths: Vec<&[u8]> = spec
                        .upserts
                        .iter()
                        .filter(|u| u.create_only)
                        .map(|u| u.path.as_bytes())
                        .collect();
                    if !create_only_paths.is_empty() {
                        preflight_worktree_durable_create_only(
                            &self.worktree_path,
                            &create_only_paths,
                        )?;
                    }
                }
                (Some(wt), cleaned)
            }
        };

        // 8. Build tree edits (writing blobs only after all preflight checks pass).
        let mut edits = Vec::with_capacity(spec.upserts.len() + spec.deletes.len());
        for &del in &spec.deletes {
            edits.push(TreeEdit {
                path: del.to_owned(),
                entry: None,
            });
        }
        let mut resolved_upserts = Vec::with_capacity(spec.upserts.len());
        for (u, cleaned) in spec.upserts.into_iter().zip(cleaned_blobs.iter()) {
            let blob_id = match u.blob_id {
                Some(id) => id,
                None => self
                    .opened
                    .repo
                    .write_blob(cleaned)
                    .map_err(|e| format!("write blob for {}: {e}", u.path))?
                    .detach(),
            };
            edits.push(TreeEdit {
                path: u.path.to_owned(),
                entry: Some((blob_id, u.mode)),
            });
            resolved_upserts.push((u, blob_id));
        }
        let new_tree = edit_tree(self.opened, Some(base_tree), &edits)?;
        if new_tree == base_tree {
            return Ok(cur_head);
        }

        let sigs = branch_signatures(self.opened, self.env, BRANCH, sig_env)?;
        let commit_msg = if spec.message.ends_with('\n') {
            spec.message.to_owned()
        } else {
            format!("{}\n", spec.message)
        };
        let commit_id = create_tasks_commit(
            self.opened,
            self.env,
            &self.opened.common_dir,
            new_tree,
            &[cur_head],
            &sigs.author,
            &sigs.committer,
            &commit_msg,
        )?;

        let mut expected = BTreeMap::new();
        expected.insert(BRANCH.to_string(), Some(cur_head));
        let tx = RefTransaction::prepare(
            self.opened,
            Some(BRANCH),
            Some(commit_id),
            &expected,
            Some(sigs.committer),
            spec.message,
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        self.head_id = commit_id;

        // 8. Mirror changes to the verified checked-out `tasks` worktree (updating
        //    only touched entries in the index so unrelated edits stay intact!).
        if let Some(wt) = wt_opened {
            self.sync_checked_out_worktree_spec(
                &wt,
                &resolved_upserts,
                &spec.deletes,
                spec.rename.as_ref().zip(rename_alias),
            )?;
        }
        Ok(commit_id)
    }

    fn sync_checked_out_worktree_spec(
        &self,
        wt_opened: &OpenedRepository,
        upserts: &[(UpsertItem<'_>, gix::ObjectId)],
        deletes: &[&str],
        alias_rename: Option<(&RenameCheck<'_>, FileIdentity)>,
    ) -> Result<(), String> {
        validate_index_format_file(&wt_opened.repo.index_path(), wt_opened.repo.object_hash())?;
        let index_modes: Vec<gix::index::entry::Mode> = upserts
            .iter()
            .map(|(u, _)| upsert_index_mode(u.mode, u.path))
            .collect::<Result<_, _>>()?;
        if let Some((ren, expected_src_id)) = alias_rename {
            let (u, _) = &upserts[0];
            install_alias_rename(
                &self.worktree_path,
                ren.source,
                ren.destination,
                u.bytes,
                u.mode,
                expected_src_id,
            )?;
        } else {
            let mut batch = WorktreeDurableBatch::new(&self.worktree_path);
            let upsert_paths: HashSet<&str> = upserts.iter().map(|(u, _)| u.path).collect();
            for (u, _) in upserts {
                let perm = if u.mode == 0o100755 {
                    Some(0o755)
                } else {
                    None
                };
                batch.write_file(u.path.as_bytes(), u.bytes, !u.create_only, perm)?;
            }
            // Flush pinned publication directories and verify intended
            // destination bindings before removing any source entries (e.g.,
            // archive/unarchive moves) so a failed installation, directory
            // swap, or crash never drops a source before its destination is
            // durable at the intended path.
            if !deletes.is_empty() {
                batch.sync_and_verify_before_deletes()?;
            }
            for &del in deletes {
                if upsert_paths.contains(del) {
                    continue;
                }
                batch.remove_entry(del.as_bytes())?;
            }
            batch.sync_directories()?;
        }
        let mut current = wt_opened
            .repo
            .open_index()
            .map_err(|e| format!("open tasks index: {e}"))?;
        let touched: HashSet<&[u8]> = upserts
            .iter()
            .map(|(u, _)| u.path.as_bytes())
            .chain(deletes.iter().map(|p| p.as_bytes()))
            .collect();
        current.remove_entries(|_, path, _| touched.contains(&path.as_bytes()));
        for ((u, blob_id), mode) in upserts.iter().zip(index_modes) {
            current.dangerously_push_entry(
                gix::index::entry::Stat::default(),
                *blob_id,
                gix::index::entry::Flags::empty(),
                mode,
                u.path.into(),
            );
        }
        current.sort_entries();
        current
            .write(Default::default(), Default::default())
            .map_err(|e| format!("write tasks index: {e}"))?;
        Ok(())
    }
}

fn upsert_index_mode(mode: u32, path: &str) -> Result<gix::index::entry::Mode, String> {
    match mode {
        0o100644 => Ok(gix::index::entry::Mode::FILE),
        0o100755 => Ok(gix::index::entry::Mode::FILE_EXECUTABLE),
        other => Err(format!("unsupported task file mode {other:#o}: {path}")),
    }
}

pub(super) struct TreeLookupCache<'a> {
    opened: &'a OpenedRepository,
    trees: HashMap<gix::ObjectId, HashMap<Vec<u8>, (u32, gix::ObjectId)>>,
}

impl<'a> TreeLookupCache<'a> {
    pub(super) fn new(opened: &'a OpenedRepository) -> Self {
        Self {
            opened,
            trees: HashMap::new(),
        }
    }

    fn tree_entries(
        &mut self,
        tree_id: gix::ObjectId,
    ) -> Result<&HashMap<Vec<u8>, (u32, gix::ObjectId)>, String> {
        if !self.trees.contains_key(&tree_id) {
            let hash_kind = self.opened.repo.object_hash();
            let obj = self
                .opened
                .repo
                .find_object(tree_id)
                .map_err(|e| format!("read tree {tree_id}: {e}"))?;
            let mut entries = HashMap::new();
            for e in TreeRefIter::from_bytes(&obj.data, hash_kind) {
                let e = e.map_err(|err| format!("parse tree: {err}"))?;
                entries.insert(
                    e.filename.as_bytes().to_vec(),
                    (e.mode.value() as u32, e.oid.to_owned()),
                );
            }
            self.trees.insert(tree_id, entries);
        }
        Ok(&self.trees[&tree_id])
    }

    pub(super) fn lookup(
        &mut self,
        root_tree: gix::ObjectId,
        rel_path: &str,
    ) -> Result<Option<(u32, gix::ObjectId)>, String> {
        let mut tree_id = root_tree;
        let mut parts = rel_path.split('/').peekable();
        while let Some(part) = parts.next() {
            let is_last = parts.peek().is_none();
            let entries = self.tree_entries(tree_id)?;
            match entries.get(part.as_bytes()).copied() {
                Some((mode, oid)) => {
                    if is_last {
                        return Ok(Some((mode, oid)));
                    } else if mode == 0o040000 {
                        tree_id = oid;
                    } else {
                        return Ok(None);
                    }
                }
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    pub(super) fn preflight_parents(
        &mut self,
        base_tree: gix::ObjectId,
        rel: &str,
    ) -> Result<(), String> {
        let mut tree_id = base_tree;
        let mut parts = rel.split('/').peekable();
        let mut prefix = String::new();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            let entries = self.tree_entries(tree_id)?;
            match entries.get(part.as_bytes()).copied() {
                Some((mode, oid)) => {
                    if mode != 0o040000 {
                        return Err(format!("directory is obstructed in tasks: {prefix}"));
                    }
                    tree_id = oid;
                }
                None => return Ok(()),
            }
        }
        Ok(())
    }
}

pub(super) fn preflight_worktree_parents(root: &Path, rel: &str) -> Result<(), String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() <= 1 {
        return Ok(());
    }
    let mut cur = root.to_path_buf();
    for &part in &parts[..parts.len() - 1] {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(format!("directory is obstructed: {}", cur.display()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("inspect {}: {e}", cur.display())),
        }
    }
    Ok(())
}

struct IndexPreflight<'a> {
    paths: HashSet<Cow<'a, str>>,
    dir_children: HashMap<Cow<'a, str>, Cow<'a, str>>,
    ticket_paths: HashMap<usize, Vec<Cow<'a, str>>>,
}

impl<'a> IndexPreflight<'a> {
    fn build(index: &'a gix::index::State, ticket_prefix: Option<&str>) -> Self {
        let entries = index.entries();
        let mut paths = HashSet::with_capacity(entries.len());
        let mut dir_children: HashMap<Cow<'a, str>, Cow<'a, str>> = HashMap::new();
        let mut ticket_paths: HashMap<usize, Vec<Cow<'a, str>>> = HashMap::new();

        for entry in entries {
            let p = entry.path(index).to_str_lossy();
            for (slash_idx, _) in p.match_indices('/') {
                let prefix_str = &p[..slash_idx];
                if !dir_children.contains_key(prefix_str) {
                    let prefix_key = match &p {
                        Cow::Borrowed(s) => Cow::Borrowed(&s[..slash_idx]),
                        Cow::Owned(s) => Cow::Owned(s[..slash_idx].to_owned()),
                    };
                    dir_children.insert(prefix_key, p.clone());
                }
            }
            if let Some(prefix) = ticket_prefix {
                let base = p.rsplit('/').next().unwrap_or(p.as_ref());
                if let Some((pref, digits, _)) = parse_ticket_base_raw(base) {
                    if pref == prefix {
                        if let Ok(n) = parse_decimal_number(digits) {
                            if in_ticket_location(p.as_ref(), n) {
                                ticket_paths.entry(n).or_default().push(p.clone());
                            }
                        }
                    }
                }
            }
            paths.insert(p);
        }

        Self {
            paths,
            dir_children,
            ticket_paths,
        }
    }

    fn find_obstruction(&self, rel: &str, reject_exact: bool) -> Option<String> {
        if reject_exact && self.paths.contains(rel) {
            return Some(rel.to_owned());
        }
        if let Some(child) = self.dir_children.get(rel) {
            return Some(child.clone().into_owned());
        }
        for (slash_idx, _) in rel.match_indices('/') {
            let ancestor = &rel[..slash_idx];
            if self.paths.contains(ancestor) {
                return Some(ancestor.to_owned());
            }
        }
        None
    }

    fn check_ticket_duplicates(
        &self,
        prefix: &str,
        number: usize,
        expected_source: &str,
    ) -> Result<(), String> {
        if let Some(paths) = self.ticket_paths.get(&number) {
            for p in paths {
                if p.as_ref() != expected_source {
                    return Err(format!(
                        "ambiguous {}: duplicate path in the task index: {p}",
                        format_id(prefix, number)
                    ));
                }
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn validate_mutation_filters(
    repo: &gix::Repository,
    records: &[ConfigRecord],
    info_rules: &ValidatedInfoRules,
    index: &gix::index::State,
    attr_source: AttrSource,
    upserts: &[UpsertItem<'_>],
    deletes: &[&str],
    moves: &[(usize, String, String, bool)],
) -> Result<Vec<Vec<u8>>, String> {
    if matches!(
        attr_source,
        AttrSource::WorktreeThenIdMapping | AttrSource::IdMappingThenWorktree
    ) && let Some(workdir) = repo.workdir()
    {
        preflight_worktree_path_ancestors(
            workdir,
            deletes
                .iter()
                .map(|p| p.as_bytes())
                .chain(upserts.iter().map(|u| u.path.as_bytes()))
                .chain(moves.iter().map(|(_, src, _, _)| src.as_bytes())),
        )?;
    }

    let ext_filters = configured_external_filters(records);
    let filter_opts = safe_filter_options_from_records(records)?;
    let mut prepared = build_attributes_stack(repo, info_rules, index, attr_source)
        .map_err(|e| format!("load attributes: {e}"))?;
    let objects = prepared.objects(repo);
    let mut attr_outcome = prepared.stack.selected_attribute_matches([
        "filter",
        "working-tree-encoding",
        "text",
        "eol",
        "ident",
    ]);
    let mut pipeline =
        gix_filter::Pipeline::new(Default::default(), repo.object_hash(), filter_opts);

    let check_filter = |attr_stack: &mut gix::worktree::Stack,
                        attr_outcome: &mut attrs::search::Outcome,
                        rel: &str|
     -> Result<(), String> {
        let platform = attr_stack
            .at_entry(
                rel.as_bytes().as_bstr(),
                Some(EntryKind::Blob.into()),
                &objects,
            )
            .map_err(|e| format!("read attributes for '{rel}': {e}"))?;
        platform.matching_attributes(attr_outcome);
        if let Some(m) = attr_outcome.iter_selected().next() {
            if let attrs::StateRef::Value(v) = m.assignment.state {
                let driver = v.as_bstr().to_str_lossy();
                if let Some(ops) = ext_filters.get(driver.as_ref()) {
                    if ops.contains("clean") || ops.contains("process") {
                        return Err(format!(
                            "path '{rel}' requires external filter '{driver}'; tasks does not execute external filters"
                        ));
                    }
                }
            }
        }
        Ok(())
    };

    for &del in deletes {
        check_filter(&mut prepared.stack, &mut attr_outcome, del)?;
    }

    let mut cleaned_all = Vec::with_capacity(upserts.len());
    for u in upserts {
        check_filter(&mut prepared.stack, &mut attr_outcome, u.path)?;
        let cleaned = clean_bytes_for_path(
            &mut pipeline,
            &mut prepared.stack,
            &objects,
            u.path,
            u.bytes,
        )?;
        if let Some(expected_oid) = u.blob_id {
            let actual_oid =
                gix::objs::compute_hash(repo.object_hash(), gix::objs::Kind::Blob, &cleaned)
                    .map_err(|e| format!("hash cleaned blob for '{}': {e}", u.path))?;
            if actual_oid != expected_oid {
                return Err(format!(
                    "{} would not preserve the committed task contents; check for local edits or conflicting Git attributes",
                    u.path
                ));
            }
        }
        cleaned_all.push(cleaned);
    }

    for (idx, (_, src, _, _)) in moves.iter().enumerate() {
        if let Some(u) = upserts.get(idx) {
            if let Some(expected_oid) = u.blob_id {
                let cleaned_src = clean_bytes_for_path(
                    &mut pipeline,
                    &mut prepared.stack,
                    &objects,
                    src,
                    u.bytes,
                )?;
                let actual_oid = gix::objs::compute_hash(
                    repo.object_hash(),
                    gix::objs::Kind::Blob,
                    &cleaned_src,
                )
                .map_err(|e| format!("hash cleaned blob for '{src}': {e}"))?;
                if actual_oid != expected_oid {
                    return Err(format!(
                        "{src} would not preserve the committed task contents; check for local edits or conflicting Git attributes"
                    ));
                }
            }
        }
    }

    Ok(cleaned_all)
}

fn clean_bytes_for_path(
    pipeline: &mut gix_filter::Pipeline,
    attr_stack: &mut gix::worktree::Stack,
    objects: &dyn gix::objs::Find,
    rel: &str,
    raw: &[u8],
) -> Result<Vec<u8>, String> {
    let outcome = pipeline
        .convert_to_git(
            std::io::Cursor::new(raw),
            Path::new(rel),
            &mut |p, out| {
                if let Ok(e) = attr_stack.at_entry(p, Some(EntryKind::Blob.into()), objects) {
                    e.matching_attributes(out);
                }
            },
            &mut |_buf| Ok(None),
        )
        .map_err(|e| format!("clean filter/encoding preflight failed for '{rel}': {e}"))?;
    match outcome {
        gix_filter::pipeline::convert::ToGitOutcome::Unchanged(_) => Ok(raw.to_vec()),
        gix_filter::pipeline::convert::ToGitOutcome::Buffer(b) => Ok(b.to_vec()),
        gix_filter::pipeline::convert::ToGitOutcome::Process(mut stream) => {
            let mut out = Vec::new();
            stream
                .read_to_end(&mut out)
                .map_err(|e| format!("clean filter/encoding preflight failed for '{rel}': {e}"))?;
            Ok(out)
        }
    }
}

fn install_alias_rename(
    root: &Path,
    source: &str,
    destination: &str,
    content: &[u8],
    mode: u32,
    expected_src_id: FileIdentity,
) -> Result<(), String> {
    let perm = if mode == 0o100755 { Some(0o755) } else { None };
    install_worktree_alias_rename(
        root,
        source.as_bytes(),
        destination.as_bytes(),
        content,
        perm,
        expected_src_id,
    )
}

fn filenames_alias_on_fs(probe_parent: &Path, a: &str, b: &str) -> Result<bool, String> {
    struct ProbeDirGuard(PathBuf);
    impl Drop for ProbeDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let probe_dir = create_private_temp_dir(probe_parent, ".tasks-alias-probe-")
        .map_err(|e| format!("create filename alias probe dir: {e}"))?;
    let _guard = ProbeDirGuard(probe_dir.clone());
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(probe_dir.join(a))
        .map_err(|e| format!("probe filename {a:?}: {e}"))?;
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(probe_dir.join(b))
    {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(true),
        Err(e) => Err(format!("probe filename {b:?}: {e}")),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn create_tasks_commit(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    signing_dir: &Path,
    tree_id: gix::ObjectId,
    parents: &[gix::ObjectId],
    author: &ActorSignature,
    committer: &ActorSignature,
    message: &str,
) -> Result<gix::ObjectId, String> {
    let records = evaluate_branch_config(opened, env, BRANCH)?;
    let policy = parse_signing_policy(&records, env.home.as_deref())?;
    if policy.sign {
        let payload = commit_buffer(opened, tree_id, parents, author, committer, message)?;
        let sig = sign_payload(
            &policy,
            &payload,
            committer,
            signing_dir,
            env.home.as_deref(),
        )?;
        return write_signed_commit(opened, &payload, &sig);
    }
    let commit = Commit {
        tree: tree_id,
        parents: parents.iter().copied().collect(),
        author: gix::actor::Signature {
            name: author.name.clone().into(),
            email: author.email.clone().into(),
            time: gix::date::Time::new(author.unix_seconds, author.offset_minutes * 60),
        },
        committer: gix::actor::Signature {
            name: committer.name.clone().into(),
            email: committer.email.clone().into(),
            time: gix::date::Time::new(committer.unix_seconds, committer.offset_minutes * 60),
        },
        encoding: None,
        message: message.into(),
        extra_headers: Vec::new(),
    };
    opened
        .repo
        .write_object(commit)
        .map_err(|e| format!("write tasks commit: {e}"))
        .map(|id| id.detach())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{OpenHooks, open_fail_closed};
    use crate::test_git::run_git;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::TempDir;

    fn literal_dir_entry_exists(dir: &Path, target: &str) -> Result<bool, String> {
        let rd = fs::read_dir(dir).map_err(|e| format!("read directory {}: {e}", dir.display()))?;
        for item in rd {
            let item = item.map_err(|e| format!("read directory {}: {e}", dir.display()))?;
            if item.file_name().as_bytes() == target.as_bytes() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[test]
    fn sync_checked_out_worktree_spec_preserves_executable_mode_without_path_chmod() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), b"hi\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "init"]);

        let env = DiscoveryEnv {
            home: Some(tmp.path().to_path_buf()),
            xdg_config_home: Some(tmp.path().join(".config")),
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.com".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.com".to_string()),
            ..SignatureEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "MODE", None, &sig_env, true).unwrap();

        let rel = "MODE-1 Exec.md";
        let initial = b"# MODE-1: Exec\n\nStatus: open\n";
        let updated = b"# MODE-1: Exec\n\nStatus: active\n";

        // 1. Update an existing file in place with mode 0o100755 (create_only = false).
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: rel,
                        bytes: initial,
                        mode: 0o100755,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "add exec task",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: rel,
                        bytes: updated,
                        mode: 0o100755,
                        blob_id: None,
                        create_only: false,
                    }],
                    deletes: Vec::new(),
                    message: "update exec task",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let task_path = store.worktree_path.join(rel);
        let meta = fs::symlink_metadata(&task_path).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read(&task_path).unwrap(), updated);
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );

        // 2. Directly exercise sync_checked_out_worktree_spec when the target slot
        //    is a symlink to an outside 0o600 file: temp-FD permissions + atomic
        //    rename replace the symlink without chmod'ing its target.
        let outside = tmp.path().join("outside-target");
        fs::write(&outside, b"secret\n").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(&task_path).unwrap();
        symlink(&outside, &task_path).unwrap();

        let wt_opened =
            open_fail_closed(&store.worktree_path, &env, &OpenHooks::default()).unwrap();
        let updated_blob_id = opened.repo.write_blob(updated).unwrap().detach();
        store
            .sync_checked_out_worktree_spec(
                &wt_opened,
                &[(
                    UpsertItem {
                        path: rel,
                        bytes: updated,
                        mode: 0o100755,
                        blob_id: Some(updated_blob_id),
                        create_only: false,
                    },
                    updated_blob_id,
                )],
                &[],
                None,
            )
            .unwrap();

        let replaced_meta = fs::symlink_metadata(&task_path).unwrap();
        assert!(replaced_meta.file_type().is_file());
        assert!(!replaced_meta.file_type().is_symlink());
        assert_eq!(replaced_meta.permissions().mode() & 0o777, 0o755);

        let outside_meta = fs::symlink_metadata(&outside).unwrap();
        assert_eq!(outside_meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read(&outside).unwrap(), b"secret\n");
        let synced_index = wt_opened.repo.open_index().unwrap();
        let synced_entry = synced_index.entry_by_path(rel.into()).unwrap();
        assert_eq!(synced_entry.id, updated_blob_id);
        assert_eq!(synced_entry.mode, gix::index::entry::Mode::FILE_EXECUTABLE);
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );
    }

    #[test]
    fn sync_checked_out_worktree_spec_updates_index_modes_directly_and_rejects_unsupported_mode() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "IDXSYNC", None, &sig_env, true).unwrap();

        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: "IDXSYNC-1 Keep.md",
                            bytes: b"# IDXSYNC-1: Keep\n\nStatus: open\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "IDXSYNC-2 Drop.md",
                            bytes: b"# IDXSYNC-2: Drop\n\nStatus: open\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                    ],
                    deletes: Vec::new(),
                    message: "seed index sync test",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let wt_opened =
            open_fail_closed(&store.worktree_path, &env, &OpenHooks::default()).unwrap();
        let regular_bytes = b"# IDXSYNC-3: Regular\n\nStatus: open\n";
        let exec_bytes = b"# IDXSYNC-4: Exec\n\nStatus: open\n";
        let regular_oid = opened.repo.write_blob(regular_bytes).unwrap().detach();
        let exec_oid = opened.repo.write_blob(exec_bytes).unwrap().detach();

        // Unsupported mode fails closed before touching disk or the index.
        let bad_err = store
            .sync_checked_out_worktree_spec(
                &wt_opened,
                &[(
                    UpsertItem {
                        path: "IDXSYNC-5 Link.md",
                        bytes: b"target",
                        mode: 0o120000,
                        blob_id: Some(regular_oid),
                        create_only: true,
                    },
                    regular_oid,
                )],
                &["IDXSYNC-2 Drop.md"],
                None,
            )
            .unwrap_err();
        assert!(bad_err.contains("unsupported task file mode"), "{bad_err}");
        assert!(store.worktree_path.join("IDXSYNC-2 Drop.md").exists());
        assert!(!store.worktree_path.join("IDXSYNC-5 Link.md").exists());

        // Direct sync applies regular (0o100644) and executable (0o100755) entries,
        // removes deleted paths, and leaves untouched index entries intact.
        store
            .sync_checked_out_worktree_spec(
                &wt_opened,
                &[
                    (
                        UpsertItem {
                            path: "IDXSYNC-3 Regular.md",
                            bytes: regular_bytes,
                            mode: 0o100644,
                            blob_id: Some(regular_oid),
                            create_only: true,
                        },
                        regular_oid,
                    ),
                    (
                        UpsertItem {
                            path: "IDXSYNC-4 Exec.md",
                            bytes: exec_bytes,
                            mode: 0o100755,
                            blob_id: Some(exec_oid),
                            create_only: true,
                        },
                        exec_oid,
                    ),
                ],
                &["IDXSYNC-2 Drop.md"],
                None,
            )
            .unwrap();

        let index = wt_opened.repo.open_index().unwrap();
        assert!(index.entry_by_path("IDXSYNC-1 Keep.md".into()).is_some());
        assert!(index.entry_by_path("IDXSYNC-2 Drop.md".into()).is_none());

        let regular_entry = index.entry_by_path("IDXSYNC-3 Regular.md".into()).unwrap();
        assert_eq!(regular_entry.id, regular_oid);
        assert_eq!(regular_entry.mode, gix::index::entry::Mode::FILE);

        let exec_entry = index.entry_by_path("IDXSYNC-4 Exec.md".into()).unwrap();
        assert_eq!(exec_entry.id, exec_oid);
        assert_eq!(exec_entry.mode, gix::index::entry::Mode::FILE_EXECUTABLE);
    }

    fn init_test_repo(tmp: &TempDir) -> (PathBuf, DiscoveryEnv, SignatureEnv) {
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), b"hi\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "init"]);

        let env = DiscoveryEnv {
            home: Some(tmp.path().to_path_buf()),
            xdg_config_home: Some(tmp.path().join(".config")),
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let sig_env = SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.com".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.com".to_string()),
            ..SignatureEnv::default()
        };
        (repo_dir, env, sig_env)
    }

    #[test]
    fn tree_lookup_cache_deduplicates_tree_decodes_and_detects_parent_obstructions() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "CACHE", None, &sig_env, false).unwrap();

        let body1 = b"# CACHE-1: One\n\nStatus: open\n";
        let body2 = b"# CACHE-2: Two\n\nStatus: open\n";
        let body1005 = b"# CACHE-1005: Thousand Five\n\nStatus: open\n";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: "CACHE-1 One.md",
                            bytes: body1,
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/0/CACHE-2 Two.md",
                            bytes: body2,
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/1000/CACHE-1005 Thousand Five.md",
                            bytes: body1005,
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "blocked",
                            bytes: b"not a dir\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                    ],
                    deletes: Vec::new(),
                    message: "seed tree",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let head_tree = opened
            .repo
            .find_commit(store.head_id)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        let mut cache = TreeLookupCache::new(&opened);

        assert!(cache.lookup(head_tree, "CACHE-1 One.md").unwrap().is_some());
        assert_eq!(cache.trees.len(), 1);
        assert!(
            cache
                .lookup(head_tree, "archive/0/CACHE-2 Two.md")
                .unwrap()
                .is_some()
        );
        assert_eq!(cache.trees.len(), 3); // root, archive, archive/0
        assert!(
            cache
                .lookup(head_tree, "archive/1000/CACHE-1005 Thousand Five.md")
                .unwrap()
                .is_some()
        );
        assert_eq!(cache.trees.len(), 4); // + archive/1000
        // Repeated lookups reuse cached decoded trees.
        assert!(
            cache
                .lookup(head_tree, "archive/0/CACHE-2 Two.md")
                .unwrap()
                .is_some()
        );
        assert!(
            cache
                .lookup(head_tree, "blocked/child.md")
                .unwrap()
                .is_none()
        );
        assert!(
            cache
                .lookup(head_tree, "missing/child.md")
                .unwrap()
                .is_none()
        );
        assert_eq!(cache.trees.len(), 4);

        cache
            .preflight_parents(head_tree, "archive/0/CACHE-3 Three.md")
            .unwrap();
        cache
            .preflight_parents(head_tree, "missing/sub/file.md")
            .unwrap();
        let err = cache
            .preflight_parents(head_tree, "blocked/child.md")
            .unwrap_err();
        assert_eq!(err, "directory is obstructed in tasks: blocked");
    }

    #[test]
    fn index_preflight_detects_exact_child_ancestor_obstructions_and_ticket_duplicates() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "IDX", None, &sig_env, true).unwrap();

        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: "IDX-1 Alpha.md",
                            bytes: b"# IDX-1: Alpha\n\nStatus: open\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/0/IDX-1 Alpha.md",
                            bytes: b"# IDX-1: Alpha\n\nStatus: open\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/0/IDX-2 Beta.md",
                            bytes: b"# IDX-2: Beta\n\nStatus: open\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "dir/sub/file.md",
                            bytes: b"hello\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "other/IDX-3 Ignored.md",
                            bytes: b"# IDX-3: Ignored\n\nStatus: open\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                    ],
                    deletes: Vec::new(),
                    message: "seed index",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let wt = open_fail_closed(&store.worktree_path, &env, &OpenHooks::default()).unwrap();
        let index = wt.repo.open_index().unwrap();
        let preflight = IndexPreflight::build(&index, Some("IDX"));

        // Exact obstruction.
        assert_eq!(
            preflight
                .find_obstruction("IDX-1 Alpha.md", true)
                .as_deref(),
            Some("IDX-1 Alpha.md")
        );
        assert_eq!(preflight.find_obstruction("IDX-1 Alpha.md", false), None);

        // Child obstruction (rel is a directory prefix of an index entry).
        assert_eq!(
            preflight.find_obstruction("dir", false).as_deref(),
            Some("dir/sub/file.md")
        );
        assert_eq!(
            preflight.find_obstruction("dir/sub", true).as_deref(),
            Some("dir/sub/file.md")
        );

        // Ancestor obstruction (an index entry is an ancestor of rel).
        assert_eq!(
            preflight
                .find_obstruction("IDX-1 Alpha.md/nested", false)
                .as_deref(),
            Some("IDX-1 Alpha.md")
        );
        assert_eq!(
            preflight
                .find_obstruction("dir/sub/file.md/deep", true)
                .as_deref(),
            Some("dir/sub/file.md")
        );

        // Unobstructed sibling.
        assert_eq!(
            preflight.find_obstruction("archive/0/IDX-3 Gamma.md", true),
            None
        );

        // Ticket duplicates.
        let dup_err = preflight
            .check_ticket_duplicates("IDX", 1, "IDX-1 Alpha.md")
            .unwrap_err();
        assert_eq!(
            dup_err,
            "ambiguous IDX-1: duplicate path in the task index: archive/0/IDX-1 Alpha.md"
        );
        preflight
            .check_ticket_duplicates("IDX", 2, "archive/0/IDX-2 Beta.md")
            .unwrap();
        // Out-of-location path `other/IDX-3 Ignored.md` does not count as a ticket duplicate.
        preflight
            .check_ticket_duplicates("IDX", 3, "IDX-3 Real.md")
            .unwrap();
    }

    #[test]
    fn prospective_commit_reuses_step5_cleaned_blobs_without_bootstrapping_checkout() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "PROSP", None, &sig_env, false).unwrap();
        assert!(!store.checked_out);
        assert!(!store.worktree_path.exists());

        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: ".gitattributes",
                        bytes: b"*.md text eol=lf\n",
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "add attributes",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();
        assert!(!store.checked_out);
        assert!(!store.worktree_path.exists());

        let crlf_body = b"# PROSP-1: Cleaned\r\n\r\nStatus: open\r\n";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: "PROSP-1 Cleaned.md",
                        bytes: crlf_body,
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "add crlf task",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        assert!(!store.checked_out);
        assert!(!store.worktree_path.exists());

        let head_tree = opened
            .repo
            .find_commit(store.head_id)
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        let mut cache = TreeLookupCache::new(&opened);
        let (_, blob_id) = cache
            .lookup(head_tree, "PROSP-1 Cleaned.md")
            .unwrap()
            .expect("committed task blob");
        let blob = opened.repo.find_blob(blob_id).unwrap().detach().data;
        assert_eq!(blob, b"# PROSP-1: Cleaned\n\nStatus: open\n");
    }

    #[test]
    fn bulk_archive_plan_and_move_round_trip_across_multiple_buckets() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "BULK", None, &sig_env, true).unwrap();

        let all_nums: Vec<usize> = (1..=5).chain(1001..=1005).chain(2001..=2005).collect();
        let count = all_nums.len();
        let files: Vec<(String, Vec<u8>)> = all_nums
            .iter()
            .map(|&n| {
                let rel = format!("BULK-{n} Task {n}.md");
                let body = format!("# BULK-{n}: Task {n}\n\nStatus: done\n").into_bytes();
                (rel, body)
            })
            .collect();
        let upserts: Vec<UpsertItem<'_>> = files
            .iter()
            .map(|(p, b)| UpsertItem {
                path: p.as_str(),
                bytes: b.as_slice(),
                mode: 0o100644,
                blob_id: None,
                create_only: true,
            })
            .collect();
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts,
                    deletes: Vec::new(),
                    message: "seed 15 tasks across 3 buckets",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let candidates = store.scan_archive_candidates().unwrap();
        assert_eq!(candidates.len(), count);
        let plan = store.plan_archive(&candidates, &HashMap::new()).unwrap();
        assert_eq!(plan.tickets.len(), count);

        let archived = store.archive_planned_tasks(&plan, &sig_env).unwrap();
        assert_eq!(archived.len(), count);
        assert!(archived.iter().all(|t| t.archived));
        assert!(store.worktree_path.join("archive/0").is_dir());
        assert!(store.worktree_path.join("archive/1000").is_dir());
        assert!(store.worktree_path.join("archive/2000").is_dir());
        assert!(store.scan(false, false).unwrap().is_empty());
        assert_eq!(store.scan(true, false).unwrap().len(), count);
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );

        let unarchived = store.move_tasks(&all_nums, false, &sig_env).unwrap();
        assert_eq!(unarchived.len(), count);
        assert!(unarchived.iter().all(|t| !t.archived));
        assert_eq!(store.scan(false, false).unwrap().len(), count);
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );
    }

    #[test]
    fn sync_checked_out_worktree_spec_handles_mixed_batched_mutations_and_alias_rename() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "DUR", None, &sig_env, true).unwrap();

        // Seed two files via create_only (one nested under new directories, one top-level).
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: "DUR-1 First.md",
                            bytes: b"# DUR-1: First\n\nStatus: open\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/0/DUR-2 Second.md",
                            bytes: b"# DUR-2: Second\n\nStatus: done\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                    ],
                    deletes: Vec::new(),
                    message: "seed durable files",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        // Mixed batch: delete one, create_only a new nested file, and overwrite an
        // existing file with create_only=false + executable mode.
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: "DUR-1 First.md",
                            bytes: b"# DUR-1: First\n\nStatus: active\n",
                            mode: 0o100755,
                            blob_id: None,
                            create_only: false,
                        },
                        UpsertItem {
                            path: "artifacts/1/note.txt",
                            bytes: b"artifact\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "nested/new/DUR-3 Updated.md",
                            bytes: b"# DUR-3: Updated\n\nStatus: open\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: false,
                        },
                    ],
                    deletes: vec!["archive/0/DUR-2 Second.md"],
                    message: "mixed batched mutation",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        assert!(
            !store
                .worktree_path
                .join("archive/0/DUR-2 Second.md")
                .exists()
        );
        assert_eq!(
            fs::read(store.worktree_path.join("DUR-1 First.md")).unwrap(),
            b"# DUR-1: First\n\nStatus: active\n"
        );
        assert_eq!(
            fs::symlink_metadata(store.worktree_path.join("DUR-1 First.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::read(store.worktree_path.join("artifacts/1/note.txt")).unwrap(),
            b"artifact\n"
        );
        assert_eq!(
            fs::read(store.worktree_path.join("nested/new/DUR-3 Updated.md")).unwrap(),
            b"# DUR-3: Updated\n\nStatus: open\n"
        );
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );

        // Directly exercise install_alias_rename (including its parent directory sync).
        let src_rel = "DUR-1 First.md";
        let dst_rel = "DUR-1 FIRST.md";
        let src_id = FileIdentity::from_metadata(
            &fs::symlink_metadata(store.worktree_path.join(src_rel)).unwrap(),
        );
        install_alias_rename(
            &store.worktree_path,
            src_rel,
            dst_rel,
            b"# DUR-1: FIRST\n\nStatus: active\n",
            0o100755,
            src_id,
        )
        .unwrap();
        assert!(literal_dir_entry_exists(&store.worktree_path, dst_rel).unwrap());
        assert_eq!(
            fs::read(store.worktree_path.join(dst_rel)).unwrap(),
            b"# DUR-1: FIRST\n\nStatus: active\n"
        );
        assert_eq!(
            fs::symlink_metadata(store.worktree_path.join(dst_rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
    }

    #[test]
    fn sync_checked_out_worktree_spec_and_alias_rename_reject_swapped_symlinked_parents() {
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "SYM", None, &sig_env, true).unwrap();

        let rel = "archive/0/SYM-1 Alpha.md";
        let renamed_rel = "archive/0/SYM-1 ALPHA.md";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: rel,
                        bytes: b"# SYM-1: Alpha\n\nStatus: done\n",
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "seed archived task",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let outside_victim = outside.join("SYM-1 Alpha.md");
        fs::write(&outside_victim, b"secret-outside\n").unwrap();
        fs::set_permissions(&outside_victim, fs::Permissions::from_mode(0o600)).unwrap();
        let outside_victim_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(&outside_victim).unwrap());

        // Simulate a parent-directory TOCTOU swap after preflight / external commit signing:
        // replace `archive/0` inside the `tasks/` worktree with a symlink to `outside`.
        fs::remove_dir_all(store.worktree_path.join("archive/0")).unwrap();
        symlink(&outside, store.worktree_path.join("archive/0")).unwrap();

        let wt_opened =
            open_fail_closed(&store.worktree_path, &env, &OpenHooks::default()).unwrap();
        let dummy_blob_id = gix::ObjectId::empty_blob(opened.repo.object_hash());

        // 1. `u.create_only == false` in `sync_checked_out_worktree_spec` refuses the
        //    symlinked parent without writing, renaming, or chmod'ing outside.
        let update_err = store
            .sync_checked_out_worktree_spec(
                &wt_opened,
                &[(
                    UpsertItem {
                        path: rel,
                        bytes: b"pwned\n",
                        mode: 0o100755,
                        blob_id: Some(dummy_blob_id),
                        create_only: false,
                    },
                    dummy_blob_id,
                )],
                &[],
                None,
            )
            .unwrap_err();
        assert!(
            update_err.contains("refusing symlinked or non-directory parent"),
            "{update_err}"
        );

        // 2. `alias_rename` in `sync_checked_out_worktree_spec` (and `install_alias_rename`)
        //    refuses the symlinked parent even when `expected_src_id` matches the outside file.
        let ren = RenameCheck {
            number: 1,
            source: rel,
            destination: renamed_rel,
        };
        let alias_err = store
            .sync_checked_out_worktree_spec(
                &wt_opened,
                &[(
                    UpsertItem {
                        path: renamed_rel,
                        bytes: b"pwned-rename\n",
                        mode: 0o100755,
                        blob_id: Some(dummy_blob_id),
                        create_only: false,
                    },
                    dummy_blob_id,
                )],
                &[rel],
                Some((&ren, outside_victim_id)),
            )
            .unwrap_err();
        assert!(
            alias_err.contains("refusing symlinked or non-directory parent"),
            "{alias_err}"
        );

        // Also test swapping the higher-level intermediate directory (`archive`) itself.
        fs::remove_dir_all(store.worktree_path.join("archive")).unwrap();
        let outside_nested = tmp.path().join("outside-nested");
        fs::create_dir_all(outside_nested.join("0")).unwrap();
        let nested_victim = outside_nested.join("0/SYM-1 Alpha.md");
        fs::write(&nested_victim, b"secret-nested\n").unwrap();
        let nested_victim_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(&nested_victim).unwrap());
        symlink(&outside_nested, store.worktree_path.join("archive")).unwrap();

        let higher_update_err = store
            .sync_checked_out_worktree_spec(
                &wt_opened,
                &[(
                    UpsertItem {
                        path: rel,
                        bytes: b"pwned-higher\n",
                        mode: 0o100644,
                        blob_id: Some(dummy_blob_id),
                        create_only: false,
                    },
                    dummy_blob_id,
                )],
                &[],
                None,
            )
            .unwrap_err();
        assert!(
            higher_update_err.contains("refusing symlinked or non-directory parent"),
            "{higher_update_err}"
        );

        let higher_alias_err = install_alias_rename(
            &store.worktree_path,
            rel,
            renamed_rel,
            b"pwned-higher-rename\n",
            0o100755,
            nested_victim_id,
        )
        .unwrap_err();
        assert!(
            higher_alias_err.contains("refusing symlinked or non-directory parent"),
            "{higher_alias_err}"
        );

        // Neither outside directory was modified, unlinked, chmod'd, or polluted with temp files.
        assert_eq!(fs::read(&outside_victim).unwrap(), b"secret-outside\n");
        assert_eq!(
            fs::symlink_metadata(&outside_victim)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let outside_entries: Vec<_> = fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(outside_entries, vec!["SYM-1 Alpha.md".to_string()]);

        assert_eq!(fs::read(&nested_victim).unwrap(), b"secret-nested\n");
        let nested_entries: Vec<_> = fs::read_dir(outside_nested.join("0"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(nested_entries, vec!["SYM-1 Alpha.md".to_string()]);
    }

    #[test]
    fn validate_mutation_filters_preflights_worktree_gitattributes_without_blocking() {
        use crate::safe_fs::MAX_CONFIG_BYTES;
        use crate::test_common::make_fifo;

        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::init(&opened, &env, "FLT", None, &sig_env, true).unwrap();
        let wt_opened =
            open_fail_closed(&store.worktree_path, &env, &OpenHooks::default()).unwrap();
        let index = wt_opened.repo.open_index().unwrap();

        let upsert = [UpsertItem {
            path: "archive/0/FLT-1 Demo.md",
            bytes: b"# FLT-1: Demo\n\nStatus: open\n",
            mode: 0o100644,
            blob_id: None,
            create_only: true,
        }];
        fs::create_dir_all(store.worktree_path.join("archive/0")).unwrap();
        fs::create_dir_all(store.worktree_path.join("moved")).unwrap();

        // 1. Root FIFO `.gitattributes` fails closed under WorktreeThenIdMapping
        //    without blocking, while IdMapping ignores worktree files.
        let root_attrs = store.worktree_path.join(".gitattributes");
        make_fifo(&root_attrs);
        let err = validate_mutation_filters(
            &wt_opened.repo,
            &wt_opened.effective_records,
            &wt_opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
            &upsert,
            &[],
            &[],
        )
        .unwrap_err();
        assert!(
            err.contains("non-regular") && err.contains(".gitattributes"),
            "expected non-regular .gitattributes error, got: {err}"
        );
        validate_mutation_filters(
            &wt_opened.repo,
            &wt_opened.effective_records,
            &wt_opened.info_rules,
            &index,
            AttrSource::IdMapping,
            &upsert,
            &[],
            &[],
        )
        .expect("IdMapping must not open worktree .gitattributes FIFO");
        fs::remove_file(&root_attrs).unwrap();

        // 2. Nested ancestor FIFO `.gitattributes` fails closed for upserts,
        //    deletes, and move sources.
        let nested_attrs = store.worktree_path.join("archive/.gitattributes");
        make_fifo(&nested_attrs);
        let upsert_err = validate_mutation_filters(
            &wt_opened.repo,
            &wt_opened.effective_records,
            &wt_opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
            &upsert,
            &[],
            &[],
        )
        .unwrap_err();
        assert!(
            upsert_err.contains("non-regular") && upsert_err.contains(".gitattributes"),
            "got: {upsert_err}"
        );

        let delete_err = validate_mutation_filters(
            &wt_opened.repo,
            &wt_opened.effective_records,
            &wt_opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
            &[],
            &["archive/0/FLT-1 Demo.md"],
            &[],
        )
        .unwrap_err();
        assert!(
            delete_err.contains("non-regular") && delete_err.contains(".gitattributes"),
            "got: {delete_err}"
        );
        fs::remove_file(&nested_attrs).unwrap();

        let move_attrs = store.worktree_path.join("moved/.gitattributes");
        make_fifo(&move_attrs);
        let move_err = validate_mutation_filters(
            &wt_opened.repo,
            &wt_opened.effective_records,
            &wt_opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
            &[],
            &[],
            &[(
                1,
                "moved/FLT-1 Old.md".to_string(),
                "FLT-1 New.md".to_string(),
                false,
            )],
        )
        .unwrap_err();
        assert!(
            move_err.contains("non-regular") && move_err.contains(".gitattributes"),
            "got: {move_err}"
        );
        fs::remove_file(&move_attrs).unwrap();

        // 3. Oversized ancestor `.gitattributes` fails closed.
        fs::File::create(&nested_attrs)
            .unwrap()
            .set_len(MAX_CONFIG_BYTES + 1)
            .unwrap();
        let big_err = validate_mutation_filters(
            &wt_opened.repo,
            &wt_opened.effective_records,
            &wt_opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
            &upsert,
            &[],
            &[],
        )
        .unwrap_err();
        assert!(
            big_err.contains("oversized") && big_err.contains(".gitattributes"),
            "got: {big_err}"
        );
        fs::remove_file(&nested_attrs).unwrap();

        // 4. Symlink (even pointing to a FIFO) and directory `.gitattributes`
        //    are ignored matching Git.
        let outside_fifo = tmp.path().join("outside-attrs.fifo");
        make_fifo(&outside_fifo);
        symlink(&outside_fifo, &nested_attrs).unwrap();
        validate_mutation_filters(
            &wt_opened.repo,
            &wt_opened.effective_records,
            &wt_opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
            &upsert,
            &[],
            &[],
        )
        .expect("symlink .gitattributes should be ignored");
        fs::remove_file(&nested_attrs).unwrap();

        fs::create_dir(&nested_attrs).unwrap();
        validate_mutation_filters(
            &wt_opened.repo,
            &wt_opened.effective_records,
            &wt_opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
            &upsert,
            &[],
            &[],
        )
        .expect("directory .gitattributes should be ignored");
        fs::remove_dir(&nested_attrs).unwrap();
    }

    #[test]
    fn commit_spec_locked_fails_before_advancing_ref_when_create_only_publication_unsupported() {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};

        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "UNSUP", None, &sig_env, true).unwrap();
        let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
        assert_eq!(store.head_id, before_head);

        let _guard = install(PublishTestHooks {
            renameat_noreplace: Some(Box::new(|_, _, _, _| {
                Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
            })),
            linkat: Some(Box::new(|_, _, _, _| {
                Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
            })),
            ..Default::default()
        });

        let err = store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: "UNSUP-1 New.md",
                        bytes: b"# UNSUP-1: New\n\nStatus: open\n",
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "create on unsupported fs",
                    require_exact_head: true,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap_err();
        assert!(
            err.contains("does not support atomic create-only publication"),
            "{err}"
        );
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head
        );
        assert_eq!(store.head_id, before_head);
        assert!(!store.worktree_path.join("UNSUP-1 New.md").exists());
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );
    }

    #[test]
    fn prospective_bootstrap_commit_fails_before_advancing_ref_or_materializing_on_unsupported_fs()
    {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};

        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "BOOT", None, &sig_env, false).unwrap();
        let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();

        let _guard = install(PublishTestHooks {
            renameat_noreplace: Some(Box::new(|_, _, _, _| {
                Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
            })),
            linkat: Some(Box::new(|_, _, _, _| {
                Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
            })),
            ..Default::default()
        });

        let err = store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: "BOOT-1 New.md",
                        bytes: b"# BOOT-1: New\n\nStatus: open\n",
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "bootstrap on unsupported fs",
                    require_exact_head: true,
                    bootstrap_checkout: true,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap_err();
        assert!(
            err.contains("does not support atomic create-only publication"),
            "{err}"
        );
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head
        );
        assert!(!store.checked_out);
        assert!(!store.worktree_path.exists());
    }

    #[test]
    fn archive_and_unarchive_fail_before_advancing_ref_or_removing_source_when_publication_unsupported()
     {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};

        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "ARCH", None, &sig_env, true).unwrap();

        let active_body = b"# ARCH-1: Active\n\nStatus: done\n";
        let archived_body = b"# ARCH-2: Archived\n\nStatus: done\n";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: "ARCH-1 Active.md",
                            bytes: active_body,
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/0/ARCH-2 Archived.md",
                            bytes: archived_body,
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                    ],
                    deletes: Vec::new(),
                    message: "seed archive tests",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();
        let candidates = store.scan_archive_candidates().unwrap();
        let plan = store.plan_archive(&candidates, &HashMap::new()).unwrap();

        let _guard = install(PublishTestHooks {
            renameat_noreplace: Some(Box::new(|_, _, _, _| {
                Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
            })),
            linkat: Some(Box::new(|_, _, _, _| {
                Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
            })),
            ..Default::default()
        });

        let move_err = store.move_tasks(&[1], true, &sig_env).unwrap_err();
        assert!(
            move_err.contains("does not support atomic create-only publication"),
            "{move_err}"
        );
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head
        );
        assert_eq!(
            fs::read(store.worktree_path.join("ARCH-1 Active.md")).unwrap(),
            active_body
        );
        assert!(
            !store
                .worktree_path
                .join("archive/0/ARCH-1 Active.md")
                .exists()
        );

        let plan_err = store.archive_planned_tasks(&plan, &sig_env).unwrap_err();
        assert!(
            plan_err.contains("does not support atomic create-only publication"),
            "{plan_err}"
        );
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head
        );
        assert_eq!(
            fs::read(store.worktree_path.join("ARCH-1 Active.md")).unwrap(),
            active_body
        );

        let unarchive_err = store.move_tasks(&[2], false, &sig_env).unwrap_err();
        assert!(
            unarchive_err.contains("does not support atomic create-only publication"),
            "{unarchive_err}"
        );
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head
        );
        assert_eq!(
            fs::read(store.worktree_path.join("archive/0/ARCH-2 Archived.md")).unwrap(),
            archived_body
        );
        assert!(!store.worktree_path.join("ARCH-2 Archived.md").exists());
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn store_create_archive_and_unarchive_succeed_without_hard_links_via_noreplace_rename() {
        use std::cell::Cell;
        use std::rc::Rc;

        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};

        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "NOLINK", None, &sig_env, true).unwrap();

        let link_calls = Rc::new(Cell::new(0usize));
        let link_calls_hook = Rc::clone(&link_calls);
        let _guard = install(PublishTestHooks {
            linkat: Some(Box::new(move |_, _, _, _| {
                link_calls_hook.set(link_calls_hook.get() + 1);
                Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
            })),
            ..Default::default()
        });

        let body = b"# NOLINK-1: No Hard Links\n\nStatus: done\n";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: "NOLINK-1 No Hard Links.md",
                        bytes: body,
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "create without hard links",
                    require_exact_head: true,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let archived = store.move_tasks(&[1], true, &sig_env).unwrap();
        assert_eq!(archived.len(), 1);
        assert!(archived[0].archived);
        assert!(
            !store
                .worktree_path
                .join("NOLINK-1 No Hard Links.md")
                .exists()
        );
        assert_eq!(
            fs::read(
                store
                    .worktree_path
                    .join("archive/0/NOLINK-1 No Hard Links.md")
            )
            .unwrap(),
            body
        );

        let unarchived = store.move_tasks(&[1], false, &sig_env).unwrap();
        assert_eq!(unarchived.len(), 1);
        assert!(!unarchived[0].archived);
        assert!(
            !store
                .worktree_path
                .join("archive/0/NOLINK-1 No Hard Links.md")
                .exists()
        );
        assert_eq!(
            fs::read(store.worktree_path.join("NOLINK-1 No Hard Links.md")).unwrap(),
            body
        );
        assert_eq!(link_calls.get(), 0);
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );
    }

    #[test]
    fn sync_checked_out_worktree_spec_preserves_archive_source_when_mirror_installation_fails() {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};

        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "KEEP", None, &sig_env, true).unwrap();

        let src_rel = "KEEP-1 Source.md";
        let dst_rel = "archive/0/KEEP-1 Source.md";
        let body = b"# KEEP-1: Source\n\nStatus: done\n";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: src_rel,
                        bytes: body,
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "seed source",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let wt_opened =
            open_fail_closed(&store.worktree_path, &env, &OpenHooks::default()).unwrap();
        let blob_id = opened.repo.write_blob(body).unwrap().detach();

        // 1. Unsupported publication during direct mirror sync leaves archive source intact.
        {
            let _guard = install(PublishTestHooks {
                renameat_noreplace: Some(Box::new(|_, _, _, _| {
                    Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
                })),
                linkat: Some(Box::new(|_, _, _, _| {
                    Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
                })),
                ..Default::default()
            });
            let err = store
                .sync_checked_out_worktree_spec(
                    &wt_opened,
                    &[(
                        UpsertItem {
                            path: dst_rel,
                            bytes: body,
                            mode: 0o100644,
                            blob_id: Some(blob_id),
                            create_only: true,
                        },
                        blob_id,
                    )],
                    &[src_rel],
                    None,
                )
                .unwrap_err();
            assert!(
                err.contains("does not support atomic create-only publication"),
                "{err}"
            );
            assert_eq!(fs::read(store.worktree_path.join(src_rel)).unwrap(), body);
            assert!(!store.worktree_path.join(dst_rel).exists());
            let idx = wt_opened.repo.open_index().unwrap();
            assert!(idx.entry_by_path(src_rel.into()).is_some());
            assert!(idx.entry_by_path(dst_rel.into()).is_none());
        }

        // 2. Destination collision during direct mirror sync also leaves archive source intact.
        fs::create_dir_all(store.worktree_path.join("archive/0")).unwrap();
        fs::write(store.worktree_path.join(dst_rel), b"preexisting\n").unwrap();
        let collide_err = store
            .sync_checked_out_worktree_spec(
                &wt_opened,
                &[(
                    UpsertItem {
                        path: dst_rel,
                        bytes: body,
                        mode: 0o100644,
                        blob_id: Some(blob_id),
                        create_only: true,
                    },
                    blob_id,
                )],
                &[src_rel],
                None,
            )
            .unwrap_err();
        let eexist_msg = std::io::Error::from_raw_os_error(libc::EEXIST).to_string();
        assert!(collide_err.contains(&eexist_msg), "{collide_err}");
        assert_eq!(fs::read(store.worktree_path.join(src_rel)).unwrap(), body);
        assert_eq!(
            fs::read(store.worktree_path.join(dst_rel)).unwrap(),
            b"preexisting\n"
        );
        let idx = wt_opened.repo.open_index().unwrap();
        assert!(idx.entry_by_path(src_rel.into()).is_some());
        assert!(idx.entry_by_path(dst_rel.into()).is_none());
    }

    #[test]
    fn commit_spec_locked_and_archive_refuse_destination_specific_publication_failure_before_moving_ref()
     {
        use std::fs::File;

        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};
        use crate::sys;

        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "DEST", None, &sig_env, true).unwrap();

        let active_body = b"# DEST-1: Active\n\nStatus: done\n";
        let seeded_archived = b"# DEST-2: Seeded\n\nStatus: done\n";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: "DEST-1 Active.md",
                            bytes: active_body,
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/0/DEST-2 Seeded.md",
                            bytes: seeded_archived,
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                    ],
                    deletes: Vec::new(),
                    message: "seed destination-specific refusal test",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let archive_bucket_dir = store.worktree_path.join("archive/0");
        let root_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(&store.worktree_path).unwrap());
        let denied_bucket_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(&archive_bucket_dir).unwrap());
        assert_eq!(root_id.dev, denied_bucket_id.dev);
        assert_ne!(root_id.ino, denied_bucket_id.ino);

        // Refuse publication ONLY into `tasks/archive/0` itself; `tasks/` on the
        // same device and any private child subdir still permit publication.
        let _guard = install(PublishTestHooks {
            renameat_noreplace: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                let target_id = FileIdentity::from_metadata(
                    &File::from(new_dir.try_clone_to_owned().unwrap())
                        .metadata()
                        .unwrap(),
                );
                if target_id == denied_bucket_id {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOTSUP));
                }
                sys::renameat_noreplace(&old_dir, old_name, &new_dir, new_name)
            })),
            linkat: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                let target_id = FileIdentity::from_metadata(
                    &File::from(new_dir.try_clone_to_owned().unwrap())
                        .metadata()
                        .unwrap(),
                );
                if target_id == denied_bucket_id {
                    return Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP));
                }
                sys::linkat(&old_dir, old_name, &new_dir, new_name)
            })),
            ..Default::default()
        });

        // 1. Creating a top-level task in `tasks/` still succeeds (not a global failure).
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: "DEST-3 Allowed.md",
                        bytes: b"# DEST-3: Allowed\n\nStatus: open\n",
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "create in allowed parent",
                    require_exact_head: true,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();
        let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();

        // 2. Archiving DEST-1 into `archive/0` refuses BEFORE advancing `refs/heads/tasks`.
        let archive_err = store.move_tasks(&[1], true, &sig_env).unwrap_err();
        assert!(
            archive_err.contains("does not support atomic create-only publication"),
            "{archive_err}"
        );
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head
        );
        assert_eq!(store.head_id, before_head);
        assert_eq!(
            fs::read(store.worktree_path.join("DEST-1 Active.md")).unwrap(),
            active_body
        );
        assert!(
            !store
                .worktree_path
                .join("archive/0/DEST-1 Active.md")
                .exists()
        );

        // 3. Mixed commit with an allowed parent (`tasks/`) first and the denied
        //    parent (`archive/0`) second on the same `st_dev` also refuses before
        //    advancing `refs/heads/tasks` or writing either file.
        let mixed_err = store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: "DEST-4 Top.md",
                            bytes: b"# DEST-4: Top\n\nStatus: open\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/0/DEST-5 Denied.md",
                            bytes: b"# DEST-5: Denied\n\nStatus: done\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                    ],
                    deletes: Vec::new(),
                    message: "mixed commit with denied destination parent",
                    require_exact_head: true,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap_err();
        assert!(
            mixed_err.contains("does not support atomic create-only publication"),
            "{mixed_err}"
        );
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head
        );
        assert!(!store.worktree_path.join("DEST-4 Top.md").exists());
        assert!(
            !store
                .worktree_path
                .join("archive/0/DEST-5 Denied.md")
                .exists()
        );
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );
    }

    #[test]
    fn archive_refuses_readonly_destination_parent_on_same_device_before_moving_ref() {
        if crate::test_common::skip_if_root(
            "read-only archive destination check in archive_refuses_readonly_destination_parent_on_same_device_before_moving_ref",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "RODEST", None, &sig_env, true).unwrap();

        let active_body = b"# RODEST-1: Active\n\nStatus: done\n";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: "RODEST-1 Active.md",
                            bytes: active_body,
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/0/RODEST-2 Seeded.md",
                            bytes: b"# RODEST-2: Seeded\n\nStatus: done\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                    ],
                    deletes: Vec::new(),
                    message: "seed readonly dest test",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let ro_dest = store.worktree_path.join("archive/0");
        let mut perms = crate::test_common::PermissionsGuard::new();
        perms.set_mode(&ro_dest, 0o555, 0o755);

        // Creating in writable `tasks/` still succeeds.
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: "RODEST-3 Allowed.md",
                        bytes: b"# RODEST-3: Allowed\n\nStatus: open\n",
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "create in writable root",
                    require_exact_head: true,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();
        let before_head = reference_exact(&opened, BRANCH).unwrap().id.unwrap();

        // Archiving into read-only `archive/0` fails in preflight before moving the ref.
        let err = store.move_tasks(&[1], true, &sig_env).unwrap_err();
        assert!(err.contains("'archive/0/RODEST-1 Active.md'"), "{err}");
        assert_eq!(
            reference_exact(&opened, BRANCH).unwrap().id.unwrap(),
            before_head
        );
        assert_eq!(
            fs::read(store.worktree_path.join("RODEST-1 Active.md")).unwrap(),
            active_body
        );
        perms.restore_now(&ro_dest);
        assert_eq!(
            run_git(&store.worktree_path, &["status", "--porcelain"]).trim(),
            ""
        );
    }

    #[test]
    fn sync_checked_out_worktree_spec_pins_dir_sync_and_refuses_delete_on_destination_swap() {
        use std::cell::RefCell;
        use std::fs::File;
        use std::rc::Rc;

        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};

        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "PIN", None, &sig_env, true).unwrap();

        let src_rel = "PIN-1 Source.md";
        let dst_rel = "archive/0/PIN-1 Source.md";
        let body = b"# PIN-1: Source\n\nStatus: done\n";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![
                        UpsertItem {
                            path: src_rel,
                            bytes: body,
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                        UpsertItem {
                            path: "archive/0/PIN-2 Seed.md",
                            bytes: b"# PIN-2: Seed\n\nStatus: done\n",
                            mode: 0o100644,
                            blob_id: None,
                            create_only: true,
                        },
                    ],
                    deletes: Vec::new(),
                    message: "seed pin sync test",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let wt_opened =
            open_fail_closed(&store.worktree_path, &env, &OpenHooks::default()).unwrap();
        let blob_id = opened.repo.write_blob(body).unwrap().detach();
        let bucket_path = store.worktree_path.join("archive/0");
        let moved_path = store.worktree_path.join("archive/0-moved");
        let orig_bucket_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(&bucket_path).unwrap());

        let synced_ids: Rc<RefCell<Vec<FileIdentity>>> = Rc::new(RefCell::new(Vec::new()));
        let synced_hook = Rc::clone(&synced_ids);
        let bucket_for_hook = bucket_path.clone();
        let moved_for_hook = moved_path.clone();

        // Swap `archive/0` to a brand-new real directory (with an imposter file)
        // right as pre-delete sync begins. Pinned sync must still flush the original
        // directory FD and verification must refuse to delete the archive source.
        let _guard = install(PublishTestHooks {
            sync_dir: Some(Box::new(move |fd, label| {
                if label == "archive/0" && !moved_for_hook.exists() {
                    fs::rename(&bucket_for_hook, &moved_for_hook).unwrap();
                    fs::create_dir(&bucket_for_hook).unwrap();
                    fs::write(bucket_for_hook.join("PIN-1 Source.md"), b"imposter\n").unwrap();
                }
                let cloned = File::from(fd.try_clone_to_owned().unwrap());
                synced_hook
                    .borrow_mut()
                    .push(FileIdentity::from_metadata(&cloned.metadata().unwrap()));
                cloned.sync_all()
            })),
            ..Default::default()
        });

        let err = store
            .sync_checked_out_worktree_spec(
                &wt_opened,
                &[(
                    UpsertItem {
                        path: dst_rel,
                        bytes: body,
                        mode: 0o100644,
                        blob_id: Some(blob_id),
                        create_only: true,
                    },
                    blob_id,
                )],
                &[src_rel],
                None,
            )
            .unwrap_err();
        assert!(
            err.contains("destination directory identity changed before delete"),
            "{err}"
        );
        let swapped_bucket_id =
            FileIdentity::from_metadata(&fs::symlink_metadata(&bucket_path).unwrap());
        assert_ne!(orig_bucket_id, swapped_bucket_id);
        assert_eq!(*synced_ids.borrow(), vec![orig_bucket_id]);
        // Delete phase refused: archive source and index entry remain intact.
        assert_eq!(fs::read(store.worktree_path.join(src_rel)).unwrap(), body);
        let idx = wt_opened.repo.open_index().unwrap();
        assert!(idx.entry_by_path(src_rel.into()).is_some());
        assert!(idx.entry_by_path(dst_rel.into()).is_none());
    }

    #[test]
    fn sync_checked_out_worktree_spec_refuses_delete_when_pre_delete_sync_or_post_sync_binding_fails()
     {
        use std::fs::File;

        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};

        let tmp = TempDir::new().unwrap();
        let (repo_dir, env, sig_env) = init_test_repo(&tmp);
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut store = TaskStore::init(&opened, &env, "GATE", None, &sig_env, true).unwrap();

        let src_rel = "GATE-1 Source.md";
        let dst_rel = "archive/0/GATE-1 Source.md";
        let body = b"# GATE-1: Source\n\nStatus: done\n";
        store
            .commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: src_rel,
                        bytes: body,
                        mode: 0o100644,
                        blob_id: None,
                        create_only: true,
                    }],
                    deletes: Vec::new(),
                    message: "seed delete gate test",
                    require_exact_head: false,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                &sig_env,
            )
            .unwrap();

        let wt_opened =
            open_fail_closed(&store.worktree_path, &env, &OpenHooks::default()).unwrap();
        let blob_id = opened.repo.write_blob(body).unwrap().detach();

        // 1. Pre-delete directory sync failure (EIO) aborts before removing archive source.
        {
            let _guard = install(PublishTestHooks {
                sync_dir: Some(Box::new(|fd, label| {
                    if label == "archive/0" {
                        return Err(std::io::Error::from_raw_os_error(libc::EIO));
                    }
                    File::from(fd.try_clone_to_owned().unwrap()).sync_all()
                })),
                ..Default::default()
            });
            let err = store
                .sync_checked_out_worktree_spec(
                    &wt_opened,
                    &[(
                        UpsertItem {
                            path: dst_rel,
                            bytes: body,
                            mode: 0o100644,
                            blob_id: Some(blob_id),
                            create_only: true,
                        },
                        blob_id,
                    )],
                    &[src_rel],
                    None,
                )
                .unwrap_err();
            assert!(err.contains("sync dir archive/0"), "{err}");
            assert_eq!(fs::read(store.worktree_path.join(src_rel)).unwrap(), body);
            let idx = wt_opened.repo.open_index().unwrap();
            assert!(idx.entry_by_path(src_rel.into()).is_some());
            assert!(idx.entry_by_path(dst_rel.into()).is_none());
        }

        // Clean up the destination from scenario 1 so scenario 2 can publish cleanly.
        fs::remove_file(store.worktree_path.join(dst_rel)).unwrap();

        // 2. Post-sync destination replacement right before verification refuses delete.
        {
            let dst_full = store.worktree_path.join(dst_rel);
            let _guard = install(PublishTestHooks {
                before_verify_published: Some(Box::new(move || {
                    fs::remove_file(&dst_full).unwrap();
                    fs::write(&dst_full, b"tampered-after-sync\n").unwrap();
                })),
                ..Default::default()
            });
            let err = store
                .sync_checked_out_worktree_spec(
                    &wt_opened,
                    &[(
                        UpsertItem {
                            path: dst_rel,
                            bytes: body,
                            mode: 0o100644,
                            blob_id: Some(blob_id),
                            create_only: true,
                        },
                        blob_id,
                    )],
                    &[src_rel],
                    None,
                )
                .unwrap_err();
            assert!(err.contains("source identity mismatch"), "{err}");
            assert_eq!(fs::read(store.worktree_path.join(src_rel)).unwrap(), body);
            let idx = wt_opened.repo.open_index().unwrap();
            assert!(idx.entry_by_path(src_rel.into()).is_some());
            assert!(idx.entry_by_path(dst_rel.into()).is_none());
        }
    }
}
