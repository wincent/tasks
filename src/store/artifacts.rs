use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{prospective_worktree_config_with_rules, repo_with_effective_config};
use crate::inspect::{reference_exact, tree_at_optional};
use crate::safe_fs::{FileIdentity, create_private_temp_dir};
use crate::state::StateLock;
use crate::transactions::SignatureEnv;

use super::bootstrap::{ValidatedCheckout, validate_checkout_state};
use super::commit::{
    CommitSpec, TreeLookupCache, UpsertItem, preflight_worktree_parents, validate_mutation_filters,
};
use super::{BRANCH, Task, TaskStore, metadata_lock_path, valid_artifact_name};

impl<'a> TaskStore<'a> {
    /// Check whether an artifact filename collides with an existing committed
    /// artifact for `task` (including case-insensitive filesystem aliases in a
    /// checked-out `tasks/` worktree).
    pub fn artifact_present(
        &self,
        task: &Task,
        name: &str,
        existing: &[String],
    ) -> Result<bool, String> {
        if existing.iter().any(|e| e == name) {
            return Ok(true);
        }
        if !self.checked_out || !valid_artifact_name(name) {
            return Ok(false);
        }
        let dir = task.artifact_directory();
        preflight_worktree_parents(&self.worktree_path, &format!("{dir}/_"))?;
        let candidate = self.worktree_path.join(&dir).join(name);
        let meta = match fs::symlink_metadata(&candidate) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("inspect {}: {e}", candidate.display())),
        };
        let cand_id = FileIdentity::from_metadata(&meta);
        for stored in existing {
            if let Ok(other) = fs::symlink_metadata(self.worktree_path.join(&dir).join(stored)) {
                if FileIdentity::from_metadata(&other) == cand_id {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// List committed artifact filenames under `storage/<ID>/`, propagating
    /// non-NotFound tree errors (such as file obstructions or invalid UTF-8).
    pub fn artifacts(&self, task: &Task) -> Result<Vec<String>, String> {
        let dir = task.artifact_directory();
        match tree_at_optional(self.opened, self.head_id, Some(&dir))? {
            Some(entries) => {
                if let Some(bad) = entries.iter().find(|e| e.invalid_utf8) {
                    return Err(format!(
                        "invalid UTF-8 filename in committed tree: {}",
                        bad.name
                    ));
                }
                let mut names: Vec<String> = entries.into_iter().map(|e| e.name).collect();
                names.sort();
                Ok(names)
            }
            None => Ok(Vec::new()),
        }
    }

    /// Store one or more files as artifacts under `storage/<ID>/`.
    pub fn store_artifacts(
        &mut self,
        task: &Task,
        files: &[(String, Vec<u8>)],
        sig_env: &SignatureEnv,
    ) -> Result<Vec<String>, String> {
        if task.archived {
            return Err(format!(
                "{} is archived; run 'tasks unarchive {}' first",
                task.id(),
                task.id()
            ));
        }
        let dir = task.artifact_directory();
        let mut seen = HashSet::with_capacity(files.len());
        let mut stored_paths = Vec::with_capacity(files.len());
        for (name, _) in files {
            if !valid_artifact_name(name) {
                return Err(format!("invalid artifact filename: {name:?}"));
            }
            if !seen.insert(name.as_str()) {
                return Err(format!(
                    "duplicate artifact name {name:?} in batch for {}",
                    task.id()
                ));
            }
            stored_paths.push(format!("{dir}/{name}"));
        }

        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;

        // Enforce exact head + validate checkout state (for both cached states) +
        // re-verify unarchived task existence under the metadata lock so a
        // concurrent archive, deletion, replacement repository, newly materialized
        // checkout, obstruction, or unexpected checkout elsewhere cannot be
        // bypassed by storing artifacts.
        let cur_head = reference_exact(self.opened, BRANCH)?
            .id
            .ok_or_else(|| "refs/heads/tasks is symbolic".to_string())?;
        if cur_head != self.head_id {
            return Err("tasks ref differs from caller expectation".to_string());
        }
        let validated_wt =
            match validate_checkout_state(self.opened, self.env, &self.worktree_path)? {
                ValidatedCheckout::CheckedOut {
                    wt,
                    head_id: wt_head_id,
                } => {
                    if wt_head_id != cur_head {
                        return Err("tasks ref differs from caller expectation".to_string());
                    }
                    self.checked_out = true;
                    Some(wt)
                }
                ValidatedCheckout::Prospective => {
                    self.checked_out = false;
                    None
                }
            };
        let fresh = self.read_working(task.number)?;

        let existing = self.artifacts(&fresh)?;
        for (name, _) in files {
            if existing.iter().any(|e| e == name) {
                return Err(format!(
                    "artifact {name:?} already exists for {}",
                    task.id()
                ));
            }
        }

        // Preflight committed tree & prospective filters BEFORE bootstrapping `tasks/`.
        let base_tree = self
            .opened
            .repo
            .find_commit(cur_head)
            .map_err(|e| format!("read tasks head: {e}"))?
            .tree_id()
            .map_err(|e| format!("read tasks tree: {e}"))?
            .detach();
        let mut tree_cache = TreeLookupCache::new(self.opened);
        for rel in &stored_paths {
            tree_cache.preflight_parents(base_tree, rel)?;
        }
        drop(tree_cache);
        let upsert_items: Vec<UpsertItem<'_>> = stored_paths
            .iter()
            .zip(files.iter())
            .map(|(rel, (_, data))| UpsertItem {
                path: rel.as_str(),
                bytes: data.as_slice(),
                mode: 0o100644,
                blob_id: None,
                create_only: true,
            })
            .collect();
        let validated_wt = match validated_wt {
            Some(wt) => wt,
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
                let _ = validate_mutation_filters(
                    &eval_repo,
                    &prospective_records,
                    &prospective_rules,
                    &prospective_index,
                    AttrSource::IdMapping,
                    &upsert_items,
                    &[],
                    &[],
                )?;
                let wt = Self::ensure_checkout_locked_validated(self.opened, self.env, cur_head)?;
                self.checked_out = true;
                wt
            }
        };

        // Preflight `storage/` and `storage/<ID>/` on disk and detect APFS
        // case-insensitive collisions (both against existing files and intra-batch!).
        preflight_worktree_parents(&self.worktree_path, &format!("{dir}/_"))?;
        let artifact_dir_full = self.worktree_path.join(&dir);
        if fs::symlink_metadata(&artifact_dir_full).is_ok() {
            let mut existing_ids: Vec<(&str, FileIdentity)> = Vec::new();
            for stored in &existing {
                if let Ok(meta) = fs::symlink_metadata(artifact_dir_full.join(stored)) {
                    existing_ids.push((stored.as_str(), FileIdentity::from_metadata(&meta)));
                }
            }
            for (name, _) in files {
                let target = artifact_dir_full.join(name);
                match fs::symlink_metadata(&target) {
                    Ok(meta) => {
                        let id = FileIdentity::from_metadata(&meta);
                        if let Some((stored, _)) = existing_ids.iter().find(|(_, eid)| *eid == id) {
                            return Err(format!(
                                "artifact {name:?} already exists for {} (collides with {stored:?})",
                                task.id()
                            ));
                        }
                        return Err(format!(
                            "artifact path already exists; preserve it before retrying: {dir}/{name}"
                        ));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("inspect {}: {e}", target.display())),
                }
            }
        }
        if files.len() > 1 {
            let probe_anchor = deepest_existing_real_dir(&self.worktree_path, &dir);
            let probe_parent = match (
                fs::symlink_metadata(&probe_anchor),
                fs::symlink_metadata(&validated_wt.git_dir),
            ) {
                (Ok(a), Ok(g))
                    if FileIdentity::from_metadata(&a).dev
                        == FileIdentity::from_metadata(&g).dev =>
                {
                    validated_wt.git_dir.as_path()
                }
                _ => probe_anchor.as_path(),
            };
            check_intra_batch_filesystem_aliases(probe_parent, files, &task.id())?;
        }

        let msg = format!("chore: store artifacts for {}", task.id());
        self.commit_spec_locked_with_checkout(
            CommitSpec {
                upserts: upsert_items,
                deletes: Vec::new(),
                message: &msg,
                require_exact_head: true,
                bootstrap_checkout: false,
                rename: None,
                moves: Vec::new(),
            },
            Some(validated_wt),
            sig_env,
        )?;
        Ok(stored_paths)
    }
}

fn deepest_existing_real_dir(root: &Path, rel_dir: &str) -> PathBuf {
    let mut cur = root.to_path_buf();
    for part in rel_dir.split('/').filter(|p| !p.is_empty()) {
        let next = cur.join(part);
        match fs::symlink_metadata(&next) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.file_type().is_dir() => cur = next,
            _ => break,
        }
    }
    cur
}

fn check_intra_batch_filesystem_aliases(
    probe_parent: &Path,
    files: &[(String, Vec<u8>)],
    task_id: &str,
) -> Result<(), String> {
    struct ProbeDirGuard(PathBuf);
    impl Drop for ProbeDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let probe_dir = create_private_temp_dir(probe_parent, ".tasks-alias-probe-")
        .map_err(|e| format!("create artifact alias probe dir: {e}"))?;
    let _guard = ProbeDirGuard(probe_dir.clone());
    for (name, _) in files {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(probe_dir.join(name))
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(format!(
                    "duplicate artifact name {name:?} in batch (filesystem alias) for {task_id}"
                ));
            }
            Err(e) => return Err(format!("probe artifact filename {name:?}: {e}")),
        }
    }
    Ok(())
}
