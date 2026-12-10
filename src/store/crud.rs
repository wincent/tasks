use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use gix::attrs;
use gix::bstr::ByteSlice;
use gix::index::entry::Flags as IndexFlags;
use gix::objs::tree::EntryKind;
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{OpenHooks, open_fail_closed, prospective_worktree_config};
use crate::history::history_paths_unsorted;
use crate::inspect::{
    peel_commit, read_head, reference_exact, references_with_prefix, require_idle, resolve_commit,
    status_and_index_audit,
};
use crate::safe_fs::{
    MAX_CONFIG_BYTES, SafeFsError, read_bounded_regular_file, validate_worktree_rel_path,
};
use crate::state::{StateLock, repo_state_dir, validate_existing_state_dir};
use crate::transactions::{SignatureEnv, validate_index_format_file};
use crate::worktrees::configured_external_filters;

use super::commit::{CommitSpec, RenameCheck, UpsertItem};
use super::{
    BRANCH, Task, TaskStore, append_note, format_id, format_new_task, in_ticket_location,
    metadata_lock_path, parse_decimal_number, parse_status, parse_task_record,
    parse_ticket_base_raw, parse_topic, resolve_task_destination, task_filename,
    valid_archive_bucket, with_status,
};

impl<'a> TaskStore<'a> {
    /// Allocate the next strictly monotonically increasing task number by
    /// scanning legacy `ledger.json`, untracked/staged files in `tasks/`, and
    /// all historical paths reachable from `refs/heads/tasks` and
    /// `refs/remotes/*/tasks` (across prefix changes) so retired numbers are
    /// never reused.
    fn next_task_number_at(&self, current_head: gix::ObjectId) -> Result<usize, String> {
        let state_dir = repo_state_dir(&self.opened.common_dir);
        validate_existing_state_dir(&state_dir)?;
        let ledger_path = state_dir.join("ledger.json");
        let mut max_num = 0usize;
        match read_bounded_regular_file(&ledger_path, true, MAX_CONFIG_BYTES) {
            Ok((bytes, _)) => {
                #[derive(serde::Deserialize)]
                struct LegacyLedger {
                    high_water: Option<i64>,
                }
                let ledger: LegacyLedger = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("read historical ticket numbers: {e}"))?;
                let Some(hw) = ledger.high_water else {
                    return Err("invalid historical ticket number high-water mark".to_string());
                };
                if hw < 0 {
                    return Err("invalid historical ticket number high-water mark".to_string());
                }
                max_num = usize::try_from(hw)
                    .map_err(|_| "invalid historical ticket number high-water mark".to_string())?;
            }
            Err(SafeFsError::NotFound) => {}
            Err(SafeFsError::NotRegularFile) => {
                return Err(format!(
                    "task must be a regular file: {}",
                    ledger_path.display()
                ));
            }
            Err(e) => {
                return Err(format!("read historical ticket numbers: {e}"));
            }
        }

        // Collect local untracked + staged entries when `tasks/` is checked out.
        let mut names: Vec<String> = Vec::new();
        if self.checked_out {
            for e in self.entries("", None)? {
                names.push(e.name);
            }
            let (archived, arch_failures) = self.archive_entries(None);
            if !arch_failures.is_empty() {
                return Err(arch_failures.join("\n"));
            }
            for e in archived {
                names.push(e.name);
            }
            let wt = open_fail_closed(&self.worktree_path, self.env, &OpenHooks::default())
                .map_err(|e| {
                    format!("open tasks worktree {}: {e}", self.worktree_path.display())
                })?;
            validate_index_format_file(&wt.repo.index_path(), wt.repo.object_hash())?;
            let index = wt
                .repo
                .open_index()
                .map_err(|e| format!("open tasks index: {e}"))?;
            for entry in index.entries() {
                names.push(entry.path(&index).to_str_lossy().into_owned());
            }
        }
        let local_count = names.len();

        // Collect commit tips from `refs/heads/tasks` and `refs/remotes/*/tasks`.
        let mut tips: Vec<gix::ObjectId> = Vec::new();
        let mut seen_tips: HashSet<gix::ObjectId> = HashSet::new();
        let current_commit = peel_commit(self.opened, current_head)?;
        if seen_tips.insert(current_commit) {
            tips.push(current_commit);
        }

        let mut remote_ref_names: Vec<String> = Vec::new();
        let mut seen_ref_names: HashSet<String> = HashSet::new();
        let mut configured_remotes: HashSet<String> = HashSet::new();
        for remote in self.opened.repo.remote_names() {
            let remote_str = remote.to_str_lossy().into_owned();
            configured_remotes.insert(remote_str.clone());
            let rname = format!("refs/remotes/{remote_str}/tasks");
            if seen_ref_names.insert(rname.clone()) {
                remote_ref_names.push(rname);
            }
        }
        for rname in references_with_prefix(self.opened, "refs/remotes/")?.into_keys() {
            if let Some(rest) = rname.strip_prefix("refs/remotes/") {
                if let Some(remote_part) = rest.strip_suffix("/tasks") {
                    if !remote_part.is_empty()
                        && (!remote_part.contains('/') || configured_remotes.contains(remote_part))
                        && seen_ref_names.insert(rname.clone())
                    {
                        remote_ref_names.push(rname);
                    }
                }
            }
        }
        for rname in remote_ref_names {
            let target = match reference_exact(self.opened, &rname) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let tip = if let Some(oid) = target.id {
                peel_commit(self.opened, oid)?
            } else {
                resolve_commit(self.opened, &rname)?
            };
            if seen_tips.insert(tip) {
                tips.push(tip);
            }
        }

        // Scan entire commit history of all tips (depth 2 covers root + archive/<bucket>/).
        let hist_paths = history_paths_unsorted(self.opened, &tips, "", 2)?;
        names.extend(hist_paths);

        // Reserve issued numbers from history even after a prefix change, while
        // ignoring unrelated non-current-prefix files in the local worktree/index.
        for (idx, name) in names.iter().enumerate() {
            let dir = match name.rfind('/') {
                Some(pos) => &name[..pos],
                None => "",
            };
            if !dir.is_empty() && !valid_archive_bucket(dir) {
                continue;
            }
            let base = name.rsplit('/').next().unwrap_or(name.as_str());
            let Some((ticket_prefix, digits, _)) = parse_ticket_base_raw(base) else {
                continue;
            };
            let is_current = ticket_prefix == self.config.prefix;
            if !is_current && idx < local_count {
                continue;
            }
            let n = match parse_decimal_number(digits) {
                Ok(n) => n,
                Err(e) => {
                    if !is_current {
                        continue;
                    }
                    return Err(format!("{name}: {e}"));
                }
            };
            if in_ticket_location(name, n) && n > max_num {
                max_num = n;
            }
        }

        max_num
            .checked_add(1)
            .ok_or_else(|| "no more task numbers are available".to_string())
    }

    /// Atomically allocate the next task number, format the task file, ensure
    /// the `tasks/` checkout exists (when `bootstrap_checkout` is true), and
    /// commit under a single metadata lock acquisition.
    pub fn create_task(
        &mut self,
        title: &str,
        topic: Option<&str>,
        body: &str,
        sig_env: &SignatureEnv,
        bootstrap_checkout: bool,
    ) -> Result<(usize, String, PathBuf), String> {
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;

        // Refresh head and checkout state under the metadata lock so concurrent
        // creators see the latest committed tasks and never allocate duplicates.
        let cur_head = reference_exact(self.opened, BRANCH)?
            .id
            .ok_or_else(|| "refs/heads/tasks is symbolic".to_string())?;
        self.head_id = cur_head;
        if !self.checked_out && fs::symlink_metadata(&self.worktree_path).is_ok() {
            Self::ensure_checkout_locked(self.opened, self.env)?;
            self.checked_out = true;
        }

        if let Some(t) = topic {
            if !super::valid_topic(t) {
                return Err(format!("invalid topic branch name {t:?}"));
            }
            super::validate_destination_name(
                t,
                &self.config.prefix,
                &self.config.task_branch_prefix,
            )?;
        }

        let n = self.next_task_number_at(cur_head)?;
        let id = format_id(&self.config.prefix, n);
        let filename = task_filename(&id, title);
        let content = format_new_task(&id, title, topic, &self.config.default_target_branch, body);
        let _ = parse_task_record(&content, &id, &filename)?;
        let msg = format!("chore: create {id}");

        self.commit_spec_locked(
            CommitSpec {
                upserts: vec![UpsertItem {
                    path: &filename,
                    bytes: content.as_bytes(),
                    mode: 0o100644,
                    blob_id: None,
                    create_only: true,
                }],
                deletes: Vec::new(),
                message: &msg,
                require_exact_head: true,
                bootstrap_checkout,
                rename: None,
                moves: Vec::new(),
            },
            sig_env,
        )?;
        Ok((n, id, self.worktree_path.join(&filename)))
    }

    /// Verify the checked-out `tasks/` worktree (if present) is idle and has no
    /// uncommitted/staged changes or safety-hiding index flags on `selected` paths.
    /// For prospective stores, verifies no external clean filters apply to `selected`.
    pub fn require_clean(&self, selected: &[&str]) -> Result<(), String> {
        for &rel in selected {
            validate_worktree_rel_path(rel.as_bytes())?;
        }
        if !self.checked_out {
            if selected.is_empty() {
                return Ok(());
            }
            let records =
                prospective_worktree_config(self.opened, self.env, "tasks", Some(BRANCH))?;
            let ext_filters = configured_external_filters(&records);
            if ext_filters.is_empty() {
                return Ok(());
            }
            let tree_id = self
                .opened
                .repo
                .find_commit(self.head_id)
                .map_err(|e| format!("read tasks commit: {e}"))?
                .tree_id()
                .map_err(|e| format!("read tasks tree: {e}"))?
                .detach();
            let index = self
                .opened
                .repo
                .index_from_tree(&tree_id)
                .map_err(|e| format!("build prospective tasks index: {e}"))?;
            let mut attr_stack = self
                .opened
                .repo
                .attributes_only(&index, AttrSource::IdMapping)
                .map_err(|e| format!("load prospective tasks attributes: {e}"))?
                .detach();
            let mut attr_out = attr_stack.selected_attribute_matches(["filter"]);
            for &rel in selected {
                let plat = attr_stack
                    .at_entry(
                        rel.as_bytes().as_bstr(),
                        Some(EntryKind::Blob.into()),
                        &self.opened.repo.objects,
                    )
                    .map_err(|e| format!("read attributes for '{rel}': {e}"))?;
                plat.matching_attributes(&mut attr_out);
                if let Some(m) = attr_out.iter_selected().next() {
                    if let attrs::StateRef::Value(v) = m.assignment.state {
                        let driver = v.as_bstr().to_str_lossy();
                        if let Some(ops) = ext_filters.get(driver.as_ref()) {
                            if ops.contains("clean") || ops.contains("process") {
                                return Err(format!(
                                    "path '{rel}' requires external filter '{driver}'; tasktool does not execute external filters"
                                ));
                            }
                        }
                    }
                }
            }
            return Ok(());
        }
        let wt = open_fail_closed(&self.worktree_path, self.env, &OpenHooks::default())
            .map_err(|e| format!("open tasks worktree {}: {e}", self.worktree_path.display()))?;
        let wt_head = read_head(&wt)?;
        if wt_head.branch.as_deref() != Some(BRANCH) {
            return Err(format!(
                "tasks worktree {} is not checked out to {BRANCH}",
                self.worktree_path.display()
            ));
        }
        require_idle(&wt, None)?;
        if selected.is_empty() {
            return Ok(());
        }
        validate_index_format_file(&wt.repo.index_path(), wt.repo.object_hash())?;
        let index = wt
            .repo
            .open_index()
            .map_err(|e| format!("open tasks index: {e}"))?;
        for &rel in selected {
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
        let (changes, audit) = status_and_index_audit(&wt, false, Some(selected))?;
        if audit.has_conflicts || !changes.is_empty() {
            return Err(format!(
                "tasks worktree {} has uncommitted changes on selected paths; commit or clean them first",
                self.worktree_path.display()
            ));
        }
        Ok(())
    }

    /// Commit file upserts & deletions atomically to `refs/heads/tasks` under
    /// the metadata lock + CAS `RefTransaction` + optional GPG/SSH commit signing,
    /// and safely mirror changes to the verified checked-out `tasks` worktree if present.
    pub fn commit_changes(
        &mut self,
        upserts: &[(&str, &[u8])],
        deletes: &[&str],
        message: &str,
        sig_env: &SignatureEnv,
    ) -> Result<gix::ObjectId, String> {
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        let items = upserts
            .iter()
            .map(|&(path, bytes)| UpsertItem {
                path,
                bytes,
                mode: 0o100644,
                blob_id: None,
                create_only: false,
            })
            .collect();
        self.commit_spec_locked(
            CommitSpec {
                upserts: items,
                deletes: deletes.to_vec(),
                message,
                require_exact_head: false,
                bootstrap_checkout: false,
                rename: None,
                moves: Vec::new(),
            },
            sig_env,
        )
    }

    /// Confirm under the metadata lock that task `number` still targets
    /// `expected_topic`, that its metadata file is clean in any `tasks/`
    /// worktree, and that `refs/heads/tasks` did not move during confirmation
    /// (matching Go `confirmMergeDestination`). Returns the pinned `refs/heads/tasks` OID.
    pub fn confirm_merge_destination(
        &mut self,
        number: usize,
        expected_topic: &str,
    ) -> Result<gix::ObjectId, String> {
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        let fresh = Self::open(self.opened, self.env)?;
        self.head_id = fresh.head_id;
        self.config = fresh.config;
        self.checked_out = fresh.checked_out;
        let head_id = self.head_id;
        let task = self.read_working(number)?;
        let actual = resolve_task_destination(&task, &self.config)?;
        if actual != expected_topic {
            return Err(format!(
                "{}: topic changed from {expected_topic:?} to {actual:?}; review and retry",
                task.id()
            ));
        }
        let rel = self.relative_path(&task);
        self.require_clean(&[&rel])?;
        let current = reference_exact(self.opened, BRANCH)?
            .id
            .ok_or_else(|| "refs/heads/tasks is symbolic".to_string())?;
        if current != head_id {
            return Err("task metadata changed during destination confirmation; retry".to_string());
        }
        Ok(head_id)
    }

    /// Atomically record a task lifecycle status (and optional `## Run result`
    /// note) under the metadata lock, verifying `expected_topic` when provided
    /// and using commit subject `chore: record <status> for <ID>` (matching Go
    /// `setResultForTopic` / `updateTask`).
    pub fn commit_status_for_topic(
        &mut self,
        number: usize,
        status: &str,
        note: Option<&str>,
        expected_topic: Option<&str>,
        sig_env: &SignatureEnv,
    ) -> Result<Task, String> {
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        let fresh = Self::open(self.opened, self.env)?;
        self.head_id = fresh.head_id;
        self.config = fresh.config;
        self.checked_out = fresh.checked_out;

        let mut task = self.read_working(number)?;
        if let Some(expected) = expected_topic {
            let actual = resolve_task_destination(&task, &self.config)?;
            if actual != expected {
                return Err(format!(
                    "{}: topic changed from {expected:?} to {actual:?}; review and retry",
                    task.id()
                ));
            }
        }
        let _ = parse_status(&task.content)?;
        let _ = parse_topic(&task.content)?;

        let mut content = with_status(&task.content, status)?;
        if let Some(n) = note {
            if !n.trim().is_empty() {
                content = append_note(
                    &content,
                    "Run result",
                    n,
                    &crate::query::format_utc_rfc3339(crate::tail::now_unix_secs()),
                );
            }
        }
        if content != task.content {
            let _ = parse_status(&content)?;
            let _ = parse_topic(&content)?;
            let rel = self.relative_path(&task);
            let msg = format!("chore: record {status} for {}", task.id());
            self.commit_spec_locked(
                CommitSpec {
                    upserts: vec![UpsertItem {
                        path: &rel,
                        bytes: content.as_bytes(),
                        mode: 0o100644,
                        blob_id: None,
                        create_only: false,
                    }],
                    deletes: Vec::new(),
                    message: &msg,
                    require_exact_head: true,
                    bootstrap_checkout: false,
                    rename: None,
                    moves: Vec::new(),
                },
                sig_env,
            )?;
            task.content = content;
            task.status = status.to_owned();
        } else {
            let rel = self.relative_path(&task);
            self.require_clean(&[&rel])?;
        }
        Ok(task)
    }

    /// Commit an in-place task file update, bootstrapping the `tasks/` checkout
    /// first if the store is prospective.
    pub fn commit_task_update(
        &mut self,
        rel: &str,
        bytes: &[u8],
        message: &str,
        sig_env: &SignatureEnv,
    ) -> Result<gix::ObjectId, String> {
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        self.commit_spec_locked(
            CommitSpec {
                upserts: vec![UpsertItem {
                    path: rel,
                    bytes,
                    mode: 0o100644,
                    blob_id: None,
                    create_only: false,
                }],
                deletes: Vec::new(),
                message,
                require_exact_head: false,
                bootstrap_checkout: true,
                rename: None,
                moves: Vec::new(),
            },
            sig_env,
        )
    }

    /// Atomically rename a task file and update its contents in a single
    /// metadata commit, checking for APFS case-insensitive collisions, hard
    /// links, index duplicates, and filter safety before committing.
    pub fn rename_task(
        &mut self,
        task: &Task,
        new_rel: &str,
        new_content: &[u8],
        message: &str,
        sig_env: &SignatureEnv,
    ) -> Result<PathBuf, String> {
        let old_rel = self.relative_path(task);
        if old_rel == new_rel {
            return Err(format!("invalid task rename: {old_rel:?} -> {new_rel:?}"));
        }
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        self.commit_spec_locked(
            CommitSpec {
                upserts: vec![UpsertItem {
                    path: new_rel,
                    bytes: new_content,
                    mode: 0o100644,
                    blob_id: None,
                    create_only: false,
                }],
                deletes: vec![&old_rel],
                message,
                require_exact_head: false,
                bootstrap_checkout: true,
                rename: Some(RenameCheck {
                    number: task.number,
                    source: &old_rel,
                    destination: new_rel,
                }),
                moves: Vec::new(),
            },
            sig_env,
        )?;
        Ok(self.worktree_path.join(new_rel))
    }
}
