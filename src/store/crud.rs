use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gix::attrs;
use gix::bstr::ByteSlice;
use gix::index::entry::Flags as IndexFlags;
use gix::objs::{CommitRef, Find, Kind as ObjectKind, TreeRefIter, tree::EntryKind};
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{
    OpenedRepository, prospective_worktree_config_with_rules, repo_with_effective_config,
};
use crate::info_rules::build_attributes_stack;
use crate::inspect::{
    peel_commit, read_head, reference_exact, references_with_prefix, require_idle, resolve_commit,
    status_and_index_audit_mandatory_untracked,
};
use crate::safe_fs::{
    MAX_CONFIG_BYTES, SafeFsError, read_bounded_regular_file, validate_worktree_rel_path,
};
use crate::state::{StateLock, atomic_write, repo_state_dir, validate_existing_state_dir};
use crate::transactions::{SignatureEnv, validate_index_format_file};
use crate::worktrees::configured_external_filters;

use super::bootstrap::{ValidatedCheckout, validate_checkout_state};
use super::commit::{CommitSpec, RenameCheck, UpsertItem};
use super::{
    ARCHIVE_BUCKET_SIZE, ARCHIVE_DIR, BRANCH, Task, TaskStore, append_note, format_id,
    format_new_task, in_ticket_location, metadata_lock_path, parse_decimal_number, parse_status,
    parse_task_record, parse_ticket_base_raw, parse_topic, resolve_task_destination, task_filename,
    valid_archive_bucket, valid_prefix, with_status,
};

impl<'a> TaskStore<'a> {
    /// Allocate the next strictly monotonically increasing task number by
    /// scanning legacy `ledger.json`, untracked/staged files in `tasks/`, and
    /// all historical paths reachable from `refs/heads/tasks` and
    /// `refs/remotes/*/tasks` (across prefix changes) so retired numbers are
    /// never reused.
    #[cfg(test)]
    fn next_task_number_at(&self, current_head: gix::ObjectId) -> Result<usize, String> {
        self.next_task_number_at_with_checkout(current_head, None)
    }

    fn next_task_number_at_with_checkout(
        &self,
        current_head: gix::ObjectId,
        validated_wt: Option<&OpenedRepository>,
    ) -> Result<usize, String> {
        let state_dir = repo_state_dir(&self.opened.common_dir);
        let state_dir_exists = validate_existing_state_dir(&state_dir)?;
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

        // Collect local untracked + staged entries when `tasks/` is checked out,
        // ignoring unrelated non-current-prefix files in the local worktree/index.
        let owned_wt;
        let checked_out_wt = match validated_wt {
            Some(wt) => Some(wt),
            None if self.checked_out => {
                match validate_checkout_state(self.opened, self.env, &self.worktree_path)? {
                    ValidatedCheckout::CheckedOut { wt, .. } => {
                        owned_wt = *wt;
                        Some(&owned_wt)
                    }
                    ValidatedCheckout::Prospective => None,
                }
            }
            None => None,
        };
        if let Some(wt) = checked_out_wt {
            let mut local_names: Vec<String> = Vec::new();
            for e in self.entries("", None)? {
                local_names.push(e.name);
            }
            let (archived, arch_failures) = self.archive_entries(None);
            if !arch_failures.is_empty() {
                return Err(arch_failures.join("\n"));
            }
            for e in archived {
                local_names.push(e.name);
            }
            validate_index_format_file(&wt.repo.index_path(), wt.repo.object_hash())?;
            let index = wt
                .repo
                .open_index()
                .map_err(|e| format!("open tasks index: {e}"))?;
            for entry in index.entries() {
                local_names.push(entry.path(&index).to_str_lossy().into_owned());
            }

            for name in &local_names {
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
                if ticket_prefix != self.config.prefix {
                    continue;
                }
                let n = parse_decimal_number(digits).map_err(|e| format!("{name}: {e}"))?;
                if in_ticket_location(name, n) && n > max_num {
                    max_num = n;
                }
            }
        }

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

        // Scan commit history of all tips (root and valid archive buckets only),
        // reserving issued numbers even after a prefix change. Bypass the
        // witness cache when object replacements are active so cached maxima
        // are never read from or persisted across an incompatible object view.
        let use_witness = !has_active_object_replacements(self.opened);
        let mut witness = if use_witness {
            load_historical_max_witness(
                &state_dir,
                state_dir_exists,
                self.opened.repo.object_hash(),
            )
        } else {
            HistoricalMaxWitness {
                entries: Vec::new(),
                needs_rewrite: false,
            }
        };
        let mut resolved: HashMap<gix::ObjectId, usize> = witness
            .entries
            .iter()
            .filter(|(_, pfx, _)| pfx == &self.config.prefix)
            .map(|(oid, _, m)| (*oid, *m))
            .collect();
        scan_historical_max_task_number(
            self.opened,
            &tips,
            &self.config.prefix,
            &mut resolved,
            &mut max_num,
        )?;
        if use_witness {
            update_historical_max_witness(
                &state_dir,
                state_dir_exists,
                &mut witness,
                &tips,
                &self.config.prefix,
                &resolved,
            )?;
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

        // Refresh head, config, and checkout state under the metadata lock so
        // concurrent creators see the latest `.tasks.yml`, committed tasks, and
        // checkout state, and never allocate duplicates.
        let (fresh, validated_wt) = Self::open_with_checkout(self.opened, self.env)?;
        self.head_id = fresh.head_id;
        self.config = fresh.config;
        self.checked_out = fresh.checked_out;
        let cur_head = self.head_id;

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

        let n = self.next_task_number_at_with_checkout(cur_head, validated_wt.as_deref())?;
        let id = format_id(&self.config.prefix, n);
        let filename = task_filename(&id, title);
        let content = format_new_task(&id, title, topic, &self.config.default_target_branch, body);
        let _ = parse_task_record(&content, &id, &filename)?;
        let msg = format!("chore: create {id}");

        self.commit_spec_locked_with_checkout(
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
            validated_wt,
            sig_env,
        )?;
        Ok((n, id, self.worktree_path.join(&filename)))
    }

    /// Verify the checked-out `tasks/` worktree (if present) is idle and has no
    /// uncommitted/staged changes or safety-hiding index flags on `selected` paths.
    /// For prospective stores, verifies no external clean filters apply to `selected`.
    pub fn require_clean(&self, selected: &[&str]) -> Result<(), String> {
        self.require_clean_with_checkout(selected, None)
    }

    fn require_clean_with_checkout(
        &self,
        selected: &[&str],
        prevalidated_wt: Option<&OpenedRepository>,
    ) -> Result<(), String> {
        for &rel in selected {
            validate_worktree_rel_path(rel.as_bytes())?;
        }
        let errors = self.check_paths_clean_with_checkout(selected, prevalidated_wt)?;
        for &rel in selected {
            if let Some(err) = errors.get(rel) {
                if err.starts_with("task index flags or conflict hide local state: ") {
                    return Err(err.clone());
                }
            }
        }
        for &rel in selected {
            if let Some(err) = errors.get(rel) {
                return Err(err.clone());
            }
        }
        Ok(())
    }

    /// Audit cleanliness of each path in `selected` in a single pass, returning
    /// per-path errors for invalid, flagged, filtered, or dirty paths while
    /// returning `Err` for worktree-wide failures (obstructed/detached checkout,
    /// active git operation, corrupt index, etc.).
    pub(crate) fn check_paths_clean(
        &self,
        selected: &[&str],
    ) -> Result<HashMap<String, String>, String> {
        self.check_paths_clean_with_checkout(selected, None)
    }

    fn check_paths_clean_with_checkout(
        &self,
        selected: &[&str],
        prevalidated_wt: Option<&OpenedRepository>,
    ) -> Result<HashMap<String, String>, String> {
        let mut path_errors: HashMap<String, String> = HashMap::new();
        let mut valid_paths: Vec<&str> = Vec::with_capacity(selected.len());
        for &rel in selected {
            match validate_worktree_rel_path(rel.as_bytes()) {
                Ok(_) => valid_paths.push(rel),
                Err(e) => {
                    path_errors.entry(rel.to_owned()).or_insert(e);
                }
            }
        }
        let owned_wt;
        let wt = match prevalidated_wt {
            Some(wt) => wt,
            None => match validate_checkout_state(self.opened, self.env, &self.worktree_path)? {
                ValidatedCheckout::CheckedOut { wt, .. } => {
                    owned_wt = *wt;
                    &owned_wt
                }
                ValidatedCheckout::Prospective => {
                    if valid_paths.is_empty() {
                        return Ok(path_errors);
                    }
                    let (records, rules) = prospective_worktree_config_with_rules(
                        self.opened,
                        self.env,
                        "tasks",
                        Some(BRANCH),
                    )?;
                    let ext_filters = configured_external_filters(&records);
                    if ext_filters.is_empty() {
                        return Ok(path_errors);
                    }
                    let eval_repo =
                        repo_with_effective_config(&self.opened.repo, &records, self.env)?;
                    let tree_id = eval_repo
                        .find_commit(self.head_id)
                        .map_err(|e| format!("read tasks commit: {e}"))?
                        .tree_id()
                        .map_err(|e| format!("read tasks tree: {e}"))?
                        .detach();
                    let index = eval_repo
                        .index_from_tree(&tree_id)
                        .map_err(|e| format!("build prospective tasks index: {e}"))?;
                    let mut prepared =
                        build_attributes_stack(&eval_repo, &rules, &index, AttrSource::IdMapping)
                            .map_err(|e| format!("load prospective tasks attributes: {e}"))?;
                    let objects = prepared.objects(&eval_repo);
                    let mut attr_out = prepared.stack.selected_attribute_matches(["filter"]);
                    for &rel in &valid_paths {
                        let plat = prepared
                            .stack
                            .at_entry(
                                rel.as_bytes().as_bstr(),
                                Some(EntryKind::Blob.into()),
                                &objects,
                            )
                            .map_err(|e| format!("read attributes for '{rel}': {e}"))?;
                        plat.matching_attributes(&mut attr_out);
                        if let Some(m) = attr_out.iter_selected().next() {
                            if let attrs::StateRef::Value(v) = m.assignment.state {
                                let driver = v.as_bstr().to_str_lossy();
                                if let Some(ops) = ext_filters.get(driver.as_ref()) {
                                    if ops.contains("clean") || ops.contains("process") {
                                        path_errors.entry(rel.to_owned()).or_insert_with(|| {
                                            format!(
                                                "path '{rel}' requires external filter '{driver}'; tasks does not execute external filters"
                                            )
                                        });
                                    }
                                }
                            }
                        }
                    }
                    return Ok(path_errors);
                }
            },
        };
        let wt_head = read_head(wt)?;
        if wt_head.branch.as_deref() != Some(BRANCH) || wt_head.id.is_none() {
            return Err(format!(
                "tasks worktree {} is not checked out to {BRANCH}",
                self.worktree_path.display()
            ));
        }
        require_idle(wt, None)?;
        if valid_paths.is_empty() {
            return Ok(path_errors);
        }
        validate_index_format_file(&wt.repo.index_path(), wt.repo.object_hash())?;
        let index = wt
            .repo
            .open_index()
            .map_err(|e| format!("open tasks index: {e}"))?;
        let mut audit_paths: Vec<&str> = Vec::with_capacity(valid_paths.len());
        for &rel in &valid_paths {
            if let Some(entry) = index.entry_by_path(rel.into()) {
                if entry.stage() != gix::index::entry::Stage::Unconflicted
                    || entry.flags.intersects(
                        IndexFlags::ASSUME_VALID
                            | IndexFlags::SKIP_WORKTREE
                            | IndexFlags::INTENT_TO_ADD,
                    )
                {
                    path_errors.entry(rel.to_owned()).or_insert_with(|| {
                        format!("task index flags or conflict hide local state: {rel}")
                    });
                    continue;
                }
            }
            audit_paths.push(rel);
        }
        if audit_paths.is_empty() {
            return Ok(path_errors);
        }
        let (changes, audit) =
            status_and_index_audit_mandatory_untracked(wt, false, Some(&audit_paths))?;
        let dirty_msg = format!(
            "tasks worktree {} has uncommitted changes on selected paths; commit or clean them first",
            self.worktree_path.display()
        );
        if audit.has_conflicts {
            for &rel in &audit_paths {
                path_errors
                    .entry(rel.to_owned())
                    .or_insert_with(|| dirty_msg.clone());
            }
        } else if !changes.is_empty() {
            let audit_set: HashSet<&str> = audit_paths.iter().copied().collect();
            for change in &changes {
                if audit_set.contains(change.path.as_str()) {
                    path_errors
                        .entry(change.path.clone())
                        .or_insert_with(|| dirty_msg.clone());
                }
                for (i, &b) in change.path.as_bytes().iter().enumerate() {
                    if b == b'/' && audit_set.contains(&change.path[..i]) {
                        path_errors
                            .entry(change.path[..i].to_owned())
                            .or_insert_with(|| dirty_msg.clone());
                    }
                }
            }
        }
        Ok(path_errors)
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
    /// worktree, and that `refs/heads/tasks` did not move during confirmation.
    /// Returns the pinned `refs/heads/tasks` OID.
    pub fn confirm_merge_destination(
        &mut self,
        number: usize,
        expected_topic: &str,
    ) -> Result<gix::ObjectId, String> {
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        let (fresh, validated_wt) = Self::open_with_checkout(self.opened, self.env)?;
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
        self.require_clean_with_checkout(&[&rel], validated_wt.as_deref())?;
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
    /// and using commit subject `chore: record <status> for <ID>`.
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
        let (fresh, validated_wt) = Self::open_with_checkout(self.opened, self.env)?;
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
            self.commit_spec_locked_with_checkout(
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
                validated_wt,
                sig_env,
            )?;
            task.content = content;
            task.status = status.to_owned();
        } else {
            let rel = self.relative_path(&task);
            self.require_clean_with_checkout(&[&rel], validated_wt.as_deref())?;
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

/// Parse a canonical archive bucket directory leaf (e.g. `b"0"`, `b"1000"`),
/// returning its bucket start if and only if `"archive/<leaf>"` satisfies
/// `valid_archive_bucket`.
fn parse_archive_bucket_leaf(raw: &[u8]) -> Option<usize> {
    if raw == b"0" {
        return Some(0);
    }
    if raw.is_empty()
        || !(b'1'..=b'9').contains(&raw[0])
        || !raw[1..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let s = std::str::from_utf8(raw).ok()?;
    let n: usize = s.parse().ok()?;
    if n.is_multiple_of(ARCHIVE_BUCKET_SIZE) {
        Some(n)
    } else {
        None
    }
}

/// Parse `<PREFIX>-<DIGITS> <RAW_TITLE>.md` directly from raw tree-entry bytes,
/// returning `(prefix, digits)` with zero allocations.
fn parse_ticket_base_raw_bytes(raw: &[u8]) -> Option<(&str, &str)> {
    let stem = raw.strip_suffix(b".md")?;
    let space = stem.iter().position(|&b| b == b' ')?;
    if space == 0 {
        return None;
    }
    let id = &stem[..space];
    let raw_title = &stem[space + 1..];
    if raw_title.is_empty() || raw_title.contains(&b'\n') || raw_title.contains(&b'/') {
        return None;
    }
    let dash = id.iter().position(|&b| b == b'-')?;
    if dash == 0 || dash + 1 == id.len() {
        return None;
    }
    let prefix = &id[..dash];
    if !prefix[0].is_ascii_uppercase()
        || !prefix
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return None;
    }
    let digits = &id[dash + 1..];
    if !(b'1'..=b'9').contains(&digits[0]) || !digits[1..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let prefix_str = std::str::from_utf8(prefix).ok()?;
    let digits_str = std::str::from_utf8(digits).ok()?;
    Some((prefix_str, digits_str))
}

fn consider_historical_entry(
    raw_name: &[u8],
    bucket_start: Option<usize>,
    current_prefix: &str,
    max_num: &mut usize,
) -> Result<(), String> {
    let Some((ticket_prefix, digits)) = parse_ticket_base_raw_bytes(raw_name) else {
        return Ok(());
    };
    let is_current = ticket_prefix == current_prefix;
    let n = match parse_decimal_number(digits) {
        Ok(n) => n,
        Err(e) => {
            if !is_current {
                return Ok(());
            }
            let base = raw_name.as_bstr().to_str_lossy();
            return match bucket_start {
                Some(bucket) => Err(format!("{ARCHIVE_DIR}/{bucket}/{base}: {e}")),
                None => Err(format!("{base}: {e}")),
            };
        }
    };
    let in_location = match bucket_start {
        None => true,
        Some(bucket) => n - (n % ARCHIVE_BUCKET_SIZE) == bucket,
    };
    if in_location && n > *max_num {
        *max_num = n;
    }
    Ok(())
}

fn load_raw_tree_into<'buf>(
    opened: &OpenedRepository,
    id: gix::ObjectId,
    buf: &'buf mut Vec<u8>,
) -> Result<&'buf [u8], String> {
    let data = opened
        .repo
        .objects
        .try_find(&id, buf)
        .map_err(|e| format!("load tree {id}: {e}"))?
        .ok_or_else(|| format!("load tree {id}: object not found"))?;
    if data.kind != ObjectKind::Tree {
        return Err(format!("expected tree object, got {:?}", data.kind));
    }
    Ok(data.data)
}

const HISTORICAL_MAX_WITNESS_FILE: &str = "historical-max-task-number";
const HISTORICAL_MAX_WITNESS_VERSION: &str = "v2";
const HISTORICAL_MAX_WITNESS_CHECKSUM_PREFIX: &str = "sha256:";
const HISTORICAL_MAX_WITNESS_ENTRIES: usize = 64;
const HISTORICAL_MAX_WITNESS_MAX_BYTES: u64 = 16 << 10;

/// Return whether the repository's object store currently applies object
/// replacements. While replacements are active, commit and tree OIDs no longer
/// uniquely determine the unreplaced object DAG, so the persisted witness cache
/// must be bypassed (neither read nor written).
fn has_active_object_replacements(opened: &OpenedRepository) -> bool {
    !opened.repo.objects.ignore_replacements
        && opened
            .repo
            .objects
            .store_ref()
            .replacements()
            .next()
            .is_some()
}

/// Compute the SHA-256 integrity checksum over the serialized witness entries.
///
/// This detects accidental corruption, truncated or unverified payloads, and
/// edits that do not update the checksum; it is an integrity check, not
/// authentication of entries written by a trusted local user.
fn historical_max_witness_checksum(entries_section: &str) -> String {
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha256);
    hasher.update(HISTORICAL_MAX_WITNESS_FILE.as_bytes());
    hasher.update(b"\n");
    hasher.update(HISTORICAL_MAX_WITNESS_VERSION.as_bytes());
    hasher.update(b"\n");
    hasher.update(entries_section.as_bytes());
    hasher
        .try_finalize()
        .expect("SHA-256 finalization is infallible")
        .to_string()
}

struct HistoricalMaxWitness {
    entries: Vec<(gix::ObjectId, String, usize)>,
    needs_rewrite: bool,
}

fn parse_historical_max_witness(
    bytes: &[u8],
    expected_hash: gix::hash::Kind,
) -> Option<Vec<(gix::ObjectId, String, usize)>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let (header, entries_section) = text.split_once('\n')?;
    let mut header_parts = header.split(' ');
    if header_parts.next()? != HISTORICAL_MAX_WITNESS_VERSION {
        return None;
    }
    let checksum_field = header_parts.next()?;
    if header_parts.next().is_some() {
        return None;
    }
    let checksum_hex = checksum_field.strip_prefix(HISTORICAL_MAX_WITNESS_CHECKSUM_PREFIX)?;
    if checksum_hex.len() != 64
        || !checksum_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    if !entries_section.is_empty() && !entries_section.ends_with('\n') {
        return None;
    }
    if historical_max_witness_checksum(entries_section) != checksum_hex {
        return None;
    }
    let mut entries: Vec<(gix::ObjectId, String, usize)> = Vec::new();
    let mut seen: HashSet<(gix::ObjectId, String)> = HashSet::new();
    if let Some(entries_body) = entries_section.strip_suffix('\n') {
        for line in entries_body.split('\n') {
            if entries.len() >= HISTORICAL_MAX_WITNESS_ENTRIES {
                return None;
            }
            let mut parts = line.split(' ');
            let oid_str = parts.next()?;
            let prefix = parts.next()?;
            let max_str = parts.next()?;
            if parts.next().is_some() {
                return None;
            }
            if !oid_str
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return None;
            }
            let oid = gix::ObjectId::from_hex(oid_str.as_bytes()).ok()?;
            if oid.kind() != expected_hash {
                return None;
            }
            if !valid_prefix(prefix) {
                return None;
            }
            let max_num = if max_str == "0" {
                0usize
            } else {
                let mb = max_str.as_bytes();
                if mb.is_empty()
                    || !(b'1'..=b'9').contains(&mb[0])
                    || !mb[1..].iter().all(u8::is_ascii_digit)
                {
                    return None;
                }
                parse_decimal_number(max_str).ok()?
            };
            if !seen.insert((oid, prefix.to_owned())) {
                return None;
            }
            entries.push((oid, prefix.to_owned(), max_num));
        }
    }
    Some(entries)
}

fn load_historical_max_witness(
    state_dir: &Path,
    state_dir_exists: bool,
    expected_hash: gix::hash::Kind,
) -> HistoricalMaxWitness {
    if !state_dir_exists {
        return HistoricalMaxWitness {
            entries: Vec::new(),
            needs_rewrite: false,
        };
    }
    let witness_path = state_dir.join(HISTORICAL_MAX_WITNESS_FILE);
    match read_bounded_regular_file(&witness_path, true, HISTORICAL_MAX_WITNESS_MAX_BYTES) {
        Ok((bytes, _)) => match parse_historical_max_witness(&bytes, expected_hash) {
            Some(entries) => HistoricalMaxWitness {
                entries,
                needs_rewrite: false,
            },
            None => HistoricalMaxWitness {
                entries: Vec::new(),
                needs_rewrite: true,
            },
        },
        Err(_) => HistoricalMaxWitness {
            entries: Vec::new(),
            needs_rewrite: true,
        },
    }
}

fn format_historical_max_witness(entries: &[(gix::ObjectId, String, usize)]) -> String {
    let mut entries_section = String::new();
    for (oid, prefix, max_num) in entries {
        let _ = writeln!(entries_section, "{oid} {prefix} {max_num}");
    }
    let checksum = historical_max_witness_checksum(&entries_section);
    let mut out = String::with_capacity(
        HISTORICAL_MAX_WITNESS_VERSION.len()
            + 1
            + HISTORICAL_MAX_WITNESS_CHECKSUM_PREFIX.len()
            + checksum.len()
            + 1
            + entries_section.len(),
    );
    let _ = writeln!(
        out,
        "{HISTORICAL_MAX_WITNESS_VERSION} {HISTORICAL_MAX_WITNESS_CHECKSUM_PREFIX}{checksum}"
    );
    out.push_str(&entries_section);
    out
}

fn update_historical_max_witness(
    state_dir: &Path,
    state_dir_exists: bool,
    witness: &mut HistoricalMaxWitness,
    tips: &[gix::ObjectId],
    current_prefix: &str,
    resolved: &HashMap<gix::ObjectId, usize>,
) -> Result<(), String> {
    if !state_dir_exists || tips.is_empty() {
        return Ok(());
    }
    let mut changed = witness.needs_rewrite;
    if !changed {
        for &tip in tips {
            let Some(&tip_max) = resolved.get(&tip) else {
                continue;
            };
            let already_present = witness
                .entries
                .iter()
                .any(|(oid, pfx, m)| *oid == tip && pfx == current_prefix && *m == tip_max);
            if !already_present {
                changed = true;
                break;
            }
        }
    }
    if !changed {
        return Ok(());
    }
    // Promote all active tips, iterating in reverse so `tips[0]` (the local
    // `refs/heads/tasks` head) sits at the back and is never evicted first.
    for &tip in tips.iter().rev() {
        let Some(&tip_max) = resolved.get(&tip) else {
            continue;
        };
        witness
            .entries
            .retain(|(oid, pfx, _)| !(*oid == tip && pfx == current_prefix));
        witness
            .entries
            .push((tip, current_prefix.to_owned(), tip_max));
    }
    if witness.entries.len() > HISTORICAL_MAX_WITNESS_ENTRIES {
        let excess = witness.entries.len() - HISTORICAL_MAX_WITNESS_ENTRIES;
        witness.entries.drain(..excess);
    }
    let mut out = format_historical_max_witness(&witness.entries);
    while out.len() > HISTORICAL_MAX_WITNESS_MAX_BYTES as usize && !witness.entries.is_empty() {
        witness.entries.remove(0);
        out = format_historical_max_witness(&witness.entries);
    }
    if out.len() <= HISTORICAL_MAX_WITNESS_MAX_BYTES as usize
        && validate_existing_state_dir(state_dir)?
    {
        let witness_path = state_dir.join(HISTORICAL_MAX_WITNESS_FILE);
        let _ = atomic_write(&witness_path, out.as_bytes());
    }
    Ok(())
}

#[derive(Default)]
struct TreeScanCache {
    root_max: HashMap<gix::ObjectId, usize>,
    archive_max: HashMap<gix::ObjectId, usize>,
    bucket_max: HashMap<(gix::ObjectId, usize), usize>,
    buf: Vec<u8>,
    buckets: Vec<(gix::ObjectId, usize)>,
}

fn scan_root_tree(
    opened: &OpenedRepository,
    root_tree_id: gix::ObjectId,
    current_prefix: &str,
    hash_kind: gix::hash::Kind,
    cache: &mut TreeScanCache,
) -> Result<usize, String> {
    if let Some(&m) = cache.root_max.get(&root_tree_id) {
        return Ok(m);
    }

    let mut local_max = 0usize;
    let mut archive_tree_id = None;
    let root_bytes = load_raw_tree_into(opened, root_tree_id, &mut cache.buf)?;
    for entry in TreeRefIter::from_bytes(root_bytes, hash_kind) {
        let entry = entry.map_err(|e| format!("parse tree entry: {e}"))?;
        let raw_name = entry.filename.as_bytes();
        if entry.mode.is_tree() {
            if raw_name == ARCHIVE_DIR.as_bytes() {
                archive_tree_id = Some(entry.oid.to_owned());
            }
            continue;
        }
        consider_historical_entry(raw_name, None, current_prefix, &mut local_max)?;
    }

    if let Some(archive_id) = archive_tree_id {
        let arch_m = if let Some(&m) = cache.archive_max.get(&archive_id) {
            m
        } else {
            let mut m = 0usize;
            cache.buckets.clear();
            let archive_bytes = load_raw_tree_into(opened, archive_id, &mut cache.buf)?;
            for entry in TreeRefIter::from_bytes(archive_bytes, hash_kind) {
                let entry = entry.map_err(|e| format!("parse tree entry: {e}"))?;
                if !entry.mode.is_tree() {
                    continue;
                }
                let Some(bucket_start) = parse_archive_bucket_leaf(entry.filename.as_bytes())
                else {
                    continue;
                };
                let bucket_id = entry.oid.to_owned();
                if let Some(&bm) = cache.bucket_max.get(&(bucket_id, bucket_start)) {
                    m = m.max(bm);
                } else {
                    cache.buckets.push((bucket_id, bucket_start));
                }
            }

            let pending_len = cache.buckets.len();
            for i in 0..pending_len {
                let (bucket_id, bucket_start) = cache.buckets[i];
                let bm = if let Some(&existing) = cache.bucket_max.get(&(bucket_id, bucket_start)) {
                    existing
                } else {
                    let mut bm = 0usize;
                    let bucket_bytes = load_raw_tree_into(opened, bucket_id, &mut cache.buf)?;
                    for entry in TreeRefIter::from_bytes(bucket_bytes, hash_kind) {
                        let entry = entry.map_err(|e| format!("parse tree entry: {e}"))?;
                        if entry.mode.is_tree() {
                            continue;
                        }
                        consider_historical_entry(
                            entry.filename.as_bytes(),
                            Some(bucket_start),
                            current_prefix,
                            &mut bm,
                        )?;
                    }
                    cache.bucket_max.insert((bucket_id, bucket_start), bm);
                    bm
                };
                m = m.max(bm);
            }
            cache.archive_max.insert(archive_id, m);
            m
        };
        local_max = local_max.max(arch_m);
    }

    cache.root_max.insert(root_tree_id, local_max);
    Ok(local_max)
}

enum CommitWalkFrame {
    Enter(gix::ObjectId),
    Finish {
        id: gix::ObjectId,
        acc: usize,
        parents: Vec<gix::ObjectId>,
    },
}

/// Walk the commit DAG reachable from `tips` and update `max_num` directly from
/// raw root and `archive/<valid_bucket>/` tree entries, never descending into
/// `storage/` or other subdirectories and avoiding per-entry `String` allocations.
///
/// Any commit already present in `resolved` (seeded from the persisted
/// `(commit_oid, current_prefix) -> max_num` witness cache) short-circuits the
/// walk without loading the commit or expanding its parents. On success, every
/// commit in `tips` has its exact ancestor maximum recorded in `resolved`.
fn scan_historical_max_task_number(
    opened: &OpenedRepository,
    tips: &[gix::ObjectId],
    current_prefix: &str,
    resolved: &mut HashMap<gix::ObjectId, usize>,
    max_num: &mut usize,
) -> Result<(), String> {
    let hash_kind = opened.repo.object_hash();
    let mut tree_cache = TreeScanCache::default();
    let mut in_progress: HashSet<gix::ObjectId> = HashSet::new();
    let mut stack: Vec<CommitWalkFrame> = Vec::new();

    for &tip in tips {
        if !resolved.contains_key(&tip) {
            stack.push(CommitWalkFrame::Enter(tip));
            while let Some(frame) = stack.pop() {
                match frame {
                    CommitWalkFrame::Enter(commit_id) => {
                        if resolved.contains_key(&commit_id) {
                            continue;
                        }
                        if !in_progress.insert(commit_id) {
                            return Err(format!(
                                "parse historical commit {commit_id}: commit cycle detected"
                            ));
                        }
                        let (root_tree_id, parent_max, pending_parents) = {
                            let data = opened
                                .repo
                                .objects
                                .try_find(&commit_id, &mut tree_cache.buf)
                                .map_err(|e| format!("read historical commit {commit_id}: {e}"))?
                                .ok_or_else(|| {
                                    format!("read historical commit {commit_id}: object not found")
                                })?;
                            if data.kind != ObjectKind::Commit {
                                return Err(format!(
                                    "parse historical commit {commit_id}: expected commit object, got {:?}",
                                    data.kind
                                ));
                            }
                            let commit = CommitRef::from_bytes(data.data, hash_kind)
                                .map_err(|e| format!("parse historical commit {commit_id}: {e}"))?;
                            let root_tree_id = commit.tree();
                            let mut parent_max = 0usize;
                            let mut pending_parents: Vec<gix::ObjectId> = Vec::new();
                            for parent in commit.parents() {
                                if let Some(&pm) = resolved.get(&parent) {
                                    parent_max = parent_max.max(pm);
                                } else {
                                    pending_parents.push(parent);
                                }
                            }
                            (root_tree_id, parent_max, pending_parents)
                        };

                        let local_max = scan_root_tree(
                            opened,
                            root_tree_id,
                            current_prefix,
                            hash_kind,
                            &mut tree_cache,
                        )?;
                        let acc = local_max.max(parent_max);

                        if pending_parents.is_empty() {
                            in_progress.remove(&commit_id);
                            resolved.insert(commit_id, acc);
                        } else if pending_parents.len() == 1 {
                            let parent = pending_parents[0];
                            stack.push(CommitWalkFrame::Finish {
                                id: commit_id,
                                acc,
                                parents: pending_parents,
                            });
                            stack.push(CommitWalkFrame::Enter(parent));
                        } else {
                            let to_enter = pending_parents.clone();
                            stack.push(CommitWalkFrame::Finish {
                                id: commit_id,
                                acc,
                                parents: pending_parents,
                            });
                            for parent in to_enter.into_iter().rev() {
                                stack.push(CommitWalkFrame::Enter(parent));
                            }
                        }
                    }
                    CommitWalkFrame::Finish {
                        id,
                        mut acc,
                        parents,
                    } => {
                        for parent in parents {
                            acc = acc.max(resolved[&parent]);
                        }
                        in_progress.remove(&id);
                        resolved.insert(id, acc);
                    }
                }
            }
        }
        *max_num = (*max_num).max(resolved[&tip]);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
    use crate::test_git::{run_git, run_git_env, run_git_stdin};
    use std::fs;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn hash_blob(repo: &Path, content: &[u8]) -> String {
        run_git_stdin(repo, &["hash-object", "-w", "--stdin"], content)
            .trim()
            .to_owned()
    }

    fn mktree_bytes(repo: &Path, input: &[u8]) -> String {
        run_git_stdin(repo, &["mktree"], input).trim().to_owned()
    }

    fn mktree(repo: &Path, entries: &[(&str, &str, &str, &str)]) -> String {
        let mut buf = String::new();
        for (mode, kind, oid, name) in entries {
            buf.push_str(&format!("{mode} {kind} {oid}\t{name}\n"));
        }
        mktree_bytes(repo, buf.as_bytes())
    }

    fn commit_tree(repo: &Path, tree: &str, parents: &[&str], ts: i64, msg: &str) -> gix::ObjectId {
        let mut args = vec!["commit-tree", tree];
        for p in parents {
            args.push("-p");
            args.push(p);
        }
        args.push("-m");
        args.push(msg);
        let ts_str = format!("{ts} +0000");
        let stdout = run_git_env(
            repo,
            &args,
            &[
                ("GIT_AUTHOR_DATE", &ts_str),
                ("GIT_COMMITTER_DATE", &ts_str),
            ],
        );
        gix::ObjectId::from_hex(stdout.trim().as_bytes()).unwrap()
    }

    fn clean_env(home: &Path) -> DiscoveryEnv {
        DiscoveryEnv {
            home: Some(home.to_path_buf()),
            xdg_config_home: Some(home.join(".config")),
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        }
    }

    fn init_store_repo(tmp: &TempDir, prefix: &str, checkout: bool) -> (PathBuf, PathBuf, String) {
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "hi\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-m", "init"]);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let sig_env = SignatureEnv {
            author_name: Some("Test".into()),
            author_email: Some("test@example.com".into()),
            author_date: Some("1700000000 +0000".into()),
            committer_name: Some("Test".into()),
            committer_email: Some("test@example.com".into()),
            committer_date: Some("1700000000 +0000".into()),
            fallback_unix_secs: 1_700_000_000,
        };
        TaskStore::init(&opened, &env, prefix, None, &sig_env, checkout).unwrap();
        let cfg_blob = hash_blob(&repo, format!("prefix: {prefix}\n").as_bytes());
        (repo, home, cfg_blob)
    }

    fn set_tasks_ref(repo: &Path, oid: gix::ObjectId) {
        run_git(repo, &["update-ref", BRANCH, &oid.to_string()]);
    }

    #[test]
    fn parse_archive_bucket_leaf_matches_valid_archive_bucket() {
        assert_eq!(parse_archive_bucket_leaf(b"0"), Some(0));
        assert_eq!(parse_archive_bucket_leaf(b"1000"), Some(1000));
        assert_eq!(parse_archive_bucket_leaf(b"25000"), Some(25_000));

        for invalid in [
            &b""[..],
            b"00",
            b"0000",
            b"+0",
            b"+1000",
            b"1",
            b"999",
            b"1001",
            b"notabucket",
            b"1000\xff",
            b"999999999999999999999999999000",
        ] {
            assert_eq!(
                parse_archive_bucket_leaf(invalid),
                None,
                "expected invalid bucket leaf for {invalid:?}"
            );
        }
    }

    #[test]
    fn parse_ticket_base_raw_bytes_matches_str_parser() {
        assert_eq!(
            parse_ticket_base_raw_bytes(b"TASKS-42 Hello world.md"),
            Some(("TASKS", "42"))
        );
        assert_eq!(
            parse_ticket_base_raw_bytes(b"A1B-999999999999999999999999 Overflow.md"),
            Some(("A1B", "999999999999999999999999"))
        );
        // Invalid UTF-8 in title still matches lossy parsing semantics.
        assert_eq!(
            parse_ticket_base_raw_bytes(b"OLD-77 Bad\xffTitle.md"),
            Some(("OLD", "77"))
        );

        for invalid in [
            &b".tasks.yml"[..],
            b"README.md",
            b"TASKS-0 Zero.md",
            b"TASKS-01 Leading zero.md",
            b"TASKS-1 .md",
            b"TASKS-1 a\nb.md",
            b"TASKS-1 a/b.md",
            b"tasks-1 Lower.md",
            b"1ABC-1 Digit prefix.md",
            b"TASKS-1-2 Extra dash.md",
            b"TASKS\xff-1 Bad prefix.md",
        ] {
            assert_eq!(
                parse_ticket_base_raw_bytes(invalid),
                None,
                "expected None for {invalid:?}"
            );
        }
    }

    #[test]
    fn next_task_number_reserves_retired_root_and_merged_numbers() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");

        // Commit 1: TASKS-5 at root.
        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-5 Retired root.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "add 5");

        // Side branch off c1: TASKS-12 at root.
        let t_side = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-12 Side branch.md"),
            ],
        );
        let c_side = commit_tree(
            &repo,
            &t_side,
            &[&c1.to_string()],
            1_700_000_002,
            "add 12 on side",
        );

        // Merge commit deletes both TASKS-5 and TASKS-12 (leaving only .tasks.yml).
        let t_empty = mktree(&repo, &[("100644", "blob", &cfg_blob, ".tasks.yml")]);
        let c_merge = commit_tree(
            &repo,
            &t_empty,
            &[&c1.to_string(), &c_side.to_string()],
            1_700_000_003,
            "merge and delete",
        );
        set_tasks_ref(&repo, c_merge);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c_merge).unwrap(), 13);
    }

    #[test]
    fn next_task_number_scans_valid_archive_buckets_and_ignores_invalid_or_misbucketed() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let nested_tree = mktree(
            &repo,
            &[(
                "100644",
                "blob",
                &blob,
                "TASKS-9995 Nested inside bucket.md",
            )],
        );

        // Valid bucket 0 contains TASKS-42 (valid), TASKS-3000 (misbucketed!), and a nested subtree.
        let bucket_0 = mktree(
            &repo,
            &[
                ("100644", "blob", &blob, "TASKS-42 Valid archived.md"),
                ("100644", "blob", &blob, "TASKS-3000 Misbucketed.md"),
                ("040000", "tree", &nested_tree, "nested"),
            ],
        );
        // Valid bucket 2000 contains TASKS-2050.
        let bucket_2000 = mktree(
            &repo,
            &[("100644", "blob", &blob, "TASKS-2050 Bucket two thousand.md")],
        );
        // Invalid bucket directories and direct file under archive/.
        let bad_bucket_tree = mktree(
            &repo,
            &[("100644", "blob", &blob, "TASKS-9999 Invalid bucket.md")],
        );
        // Same tree OID shared under archive/1000 (misbucketed for 500) and later under archive/0 (valid for 500).
        let shared_bucket_tree = mktree(
            &repo,
            &[("100644", "blob", &blob, "TASKS-500 Shared tree OID.md")],
        );

        // Commit 1: puts shared_bucket_tree under archive/1000 (wrong bucket for 500) + invalid buckets.
        let archive_1 = mktree(
            &repo,
            &[
                ("040000", "tree", &shared_bucket_tree, "1000"),
                ("040000", "tree", &bad_bucket_tree, "notabucket"),
                ("040000", "tree", &bad_bucket_tree, "0000"),
                ("040000", "tree", &bad_bucket_tree, "123"),
                ("100644", "blob", &blob, "TASKS-9996 Direct in archive.md"),
            ],
        );
        let root_1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("040000", "tree", &archive_1, "archive"),
                // A tree entry at root whose name looks like a ticket must be ignored.
                (
                    "040000",
                    "tree",
                    &bad_bucket_tree,
                    "TASKS-9994 Tree entry.md",
                ),
            ],
        );
        let c1 = commit_tree(
            &repo,
            &root_1,
            &[],
            1_700_000_001,
            "misbucketed shared tree",
        );

        // Before placing shared_bucket_tree under archive/0, nothing valid was recorded -> next is 1.
        set_tasks_ref(&repo, c1);
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 1);

        // Commit 2: places the exact same shared_bucket_tree OID under archive/0 -> TASKS-500 must be counted!
        let archive_2 = mktree(&repo, &[("040000", "tree", &shared_bucket_tree, "0")]);
        let root_2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("040000", "tree", &archive_2, "archive"),
            ],
        );
        let c2 = commit_tree(
            &repo,
            &root_2,
            &[&c1.to_string()],
            1_700_000_002,
            "shared tree in bucket 0",
        );
        set_tasks_ref(&repo, c2);
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 501);

        // Commit 3: archive/0 and archive/2000 -> TASKS-2050 is max valid number -> next is 2051.
        let archive_3 = mktree(
            &repo,
            &[
                ("040000", "tree", &bucket_0, "0"),
                ("040000", "tree", &bucket_2000, "2000"),
            ],
        );
        let root_3 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("040000", "tree", &archive_3, "archive"),
            ],
        );
        let c3 = commit_tree(
            &repo,
            &root_3,
            &[&c2.to_string()],
            1_700_000_003,
            "valid buckets",
        );
        set_tasks_ref(&repo, c3);
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c3).unwrap(), 2051);
    }

    #[test]
    fn next_task_number_never_descends_into_storage_or_other_subtrees() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"artifact\n");

        // Real storage/ subtree with high-numbered and overflowing ticket-like filenames.
        let artifact_dir = mktree(
            &repo,
            &[
                ("100644", "blob", &blob, "TASKS-8888 Artifact.md"),
                (
                    "100644",
                    "blob",
                    &blob,
                    "TASKS-999999999999999999999999999 Overflow artifact.md",
                ),
            ],
        );
        let storage_tree = mktree(
            &repo,
            &[
                ("040000", "tree", &artifact_dir, "TASKS-1"),
                ("100644", "blob", &blob, "TASKS-7777 Direct in storage.md"),
            ],
        );
        let other_tree = mktree(
            &repo,
            &[("100644", "blob", &blob, "TASKS-6666 Other dir.md")],
        );
        let root_1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-3 Real task.md"),
                ("040000", "tree", &storage_tree, "storage"),
                ("040000", "tree", &other_tree, "other"),
            ],
        );
        let c1 = commit_tree(&repo, &root_1, &[], 1_700_000_001, "with storage");

        // Commit 2: `storage` points to a missing tree OID (via `mktree --missing`),
        // proving the scanner never even attempts to load `storage/` from the ODB.
        let missing_oid = "1111111111111111111111111111111111111111";
        let root_2_spec =
            format!("100644 blob {cfg_blob}\t.tasks.yml\n040000 tree {missing_oid}\tstorage\n");
        let root_2 = run_git_stdin(&repo, &["mktree", "--missing"], root_2_spec.as_bytes())
            .trim()
            .to_owned();
        let c2 = commit_tree(
            &repo,
            &root_2,
            &[&c1.to_string()],
            1_700_000_002,
            "missing storage tree",
        );
        set_tasks_ref(&repo, c2);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 4);
    }

    #[test]
    fn next_task_number_preserves_prefix_change_and_non_utf8_history_invariants() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, _) = init_store_repo(&tmp, "NEW", true);
        let cfg_old = hash_blob(&repo, b"prefix: OLD\n");
        let cfg_new = hash_blob(&repo, b"prefix: NEW\n");
        let blob = hash_blob(&repo, b"# ticket\n");

        // Commit 1 (under OLD prefix): OLD-50 at root + LEGACY-1025 in archive/1000
        // + non-UTF8 filename OLD-1030 Bad\xffTitle.md at root.
        let bucket_1000 = mktree(
            &repo,
            &[("100644", "blob", &blob, "LEGACY-1025 Archived legacy.md")],
        );
        let archive_tree = mktree(&repo, &[("040000", "tree", &bucket_1000, "1000")]);
        let mut root_1_bytes = Vec::new();
        root_1_bytes.extend_from_slice(format!("100644 blob {cfg_old}\t.tasks.yml\n").as_bytes());
        root_1_bytes.extend_from_slice(format!("040000 tree {archive_tree}\tarchive\n").as_bytes());
        root_1_bytes
            .extend_from_slice(format!("100644 blob {blob}\tOLD-50 Root old.md\n").as_bytes());
        root_1_bytes.extend_from_slice(format!("100644 blob {blob}\t").as_bytes());
        root_1_bytes.extend_from_slice(b"OLD-1030 Bad\xffTitle.md\n");
        let root_1 = mktree_bytes(&repo, &root_1_bytes);
        let c1 = commit_tree(&repo, &root_1, &[], 1_700_000_001, "old prefix");

        // Commit 2: switch prefix to NEW and clear old files.
        let root_2 = mktree(&repo, &[("100644", "blob", &cfg_new, ".tasks.yml")]);
        let c2 = commit_tree(
            &repo,
            &root_2,
            &[&c1.to_string()],
            1_700_000_002,
            "switch to NEW",
        );
        let tasks_dir = repo.join("tasks");
        run_git(&tasks_dir, &["reset", "--hard", &c2.to_string()]);
        set_tasks_ref(&repo, c2);

        // Foreign-prefix local untracked file must be ignored, while historical OLD-1030 is reserved.
        fs::write(tasks_dir.join("FOREIGN-9999 Local.md"), "local\n").unwrap();

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 1031);
    }

    #[test]
    fn next_task_number_overflow_semantics_for_current_and_foreign_prefixes() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();

        // 1. Foreign-prefix overflow at root and in valid archive bucket, plus current-prefix
        //    overflow in an invalid archive bucket, must all be ignored without error.
        let bad_bucket = mktree(
            &repo,
            &[(
                "100644",
                "blob",
                &blob,
                "TASKS-99999999999999999999999999 Bad bucket overflow.md",
            )],
        );
        let bucket_0_foreign = mktree(
            &repo,
            &[(
                "100644",
                "blob",
                &blob,
                "OLD-99999999999999999999999999 Archived foreign overflow.md",
            )],
        );
        let archive_ok = mktree(
            &repo,
            &[
                ("040000", "tree", &bucket_0_foreign, "0"),
                ("040000", "tree", &bad_bucket, "notabucket"),
            ],
        );
        let root_ok = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-7 Valid.md"),
                (
                    "100644",
                    "blob",
                    &blob,
                    "OLD-99999999999999999999999999 Root foreign overflow.md",
                ),
                ("040000", "tree", &archive_ok, "archive"),
            ],
        );
        let c_ok = commit_tree(&repo, &root_ok, &[], 1_700_000_001, "ignored overflows");
        set_tasks_ref(&repo, c_ok);
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c_ok).unwrap(), 8);

        // 2. Current-prefix overflow at root (isize::MAX + 1 = 9223372036854775808) errors.
        let root_overflow = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                (
                    "100644",
                    "blob",
                    &blob,
                    "TASKS-9223372036854775808 Too big.md",
                ),
            ],
        );
        let c_root_ov = commit_tree(&repo, &root_overflow, &[], 1_700_000_002, "root overflow");
        set_tasks_ref(&repo, c_root_ov);
        let store = TaskStore::open(&opened, &env).unwrap();
        let err = store.next_task_number_at(c_root_ov).unwrap_err();
        assert_eq!(
            err,
            "TASKS-9223372036854775808 Too big.md: ticket number exceeds supported integer range"
        );

        // 3. Current-prefix overflow in a valid archive bucket errors with bucket-qualified path.
        let bucket_0_ov = mktree(
            &repo,
            &[(
                "100644",
                "blob",
                &blob,
                "TASKS-99999999999999999999999999 Archived overflow.md",
            )],
        );
        let archive_ov = mktree(&repo, &[("040000", "tree", &bucket_0_ov, "0")]);
        let root_arch_ov = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("040000", "tree", &archive_ov, "archive"),
            ],
        );
        let c_arch_ov = commit_tree(&repo, &root_arch_ov, &[], 1_700_000_003, "arch overflow");
        set_tasks_ref(&repo, c_arch_ov);
        let store = TaskStore::open(&opened, &env).unwrap();
        let err = store.next_task_number_at(c_arch_ov).unwrap_err();
        assert_eq!(
            err,
            "archive/0/TASKS-99999999999999999999999999 Archived overflow.md: ticket number exceeds supported integer range"
        );
    }

    fn witness_file_path(common_dir: &Path) -> PathBuf {
        repo_state_dir(common_dir).join(HISTORICAL_MAX_WITNESS_FILE)
    }

    fn remove_loose_object(common_dir: &Path, oid: gix::ObjectId) {
        let hex = oid.to_string();
        let path = common_dir.join("objects").join(&hex[..2]).join(&hex[2..]);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn next_task_number_witness_short_circuits_cached_ancestors() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-5 First.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "c1");

        let t2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-12 Second.md"),
            ],
        );
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_002, "c2");

        let t3 = mktree(&repo, &[("100644", "blob", &cfg_blob, ".tasks.yml")]);
        let c3 = commit_tree(&repo, &t3, &[&c2.to_string()], 1_700_000_003, "c3");

        // Warm the witness on c2.
        set_tasks_ref(&repo, c2);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 13);

        let wpath = witness_file_path(&opened.common_dir);
        let witness_text = fs::read_to_string(&wpath).unwrap();
        assert!(witness_text.contains(&format!("{c2} TASKS 12\n")));

        // Delete loose commit objects for both c1 and c2: scanning c3 must
        // stop at the cached witness for c2 without reading c2 or c1 from ODB.
        remove_loose_object(&opened.common_dir, c1);
        remove_loose_object(&opened.common_dir, c2);
        set_tasks_ref(&repo, c3);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c3).unwrap(), 13);

        let witness_text = fs::read_to_string(&wpath).unwrap();
        assert!(witness_text.contains(&format!("{c3} TASKS 12\n")));

        // Removing the witness forces a full walk, which now fails on missing c2,
        // proving the prior scan genuinely short-circuited via the witness.
        fs::remove_file(&wpath).unwrap();
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        let err = store.next_task_number_at(c3).unwrap_err();
        assert!(
            err.contains(&format!("read historical commit {c2}")),
            "expected missing commit {c2} error, got: {err}"
        );
    }

    #[test]
    fn next_task_number_witness_respects_prefix_changes_and_overflow_semantics() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, _) = init_store_repo(&tmp, "OLD", false);
        let cfg_old = hash_blob(&repo, b"prefix: OLD\n");
        let cfg_new = hash_blob(&repo, b"prefix: NEW\n");
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        // c1 under OLD has an overflowing NEW-prefixed entry (ignored while OLD is active).
        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_old, ".tasks.yml"),
                ("100644", "blob", &blob, "OLD-10 Active.md"),
                (
                    "100644",
                    "blob",
                    &blob,
                    "NEW-99999999999999999999999999 Overflow.md",
                ),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "old prefix");
        set_tasks_ref(&repo, c1);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 11);

        let wpath = witness_file_path(&opened.common_dir);
        let witness_before = fs::read_to_string(&wpath).unwrap();
        assert!(witness_before.contains(&format!("{c1} OLD 10\n")));

        // c2 switches prefix to NEW and removes the overflowing file from its own tree;
        // scanning under NEW must NOT short-circuit on `(c1, OLD)` and must error on c1.
        let t2 = mktree(&repo, &[("100644", "blob", &cfg_new, ".tasks.yml")]);
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_002, "switch");
        set_tasks_ref(&repo, c2);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        let err = store.next_task_number_at(c2).unwrap_err();
        assert_eq!(
            err,
            "NEW-99999999999999999999999999 Overflow.md: ticket number exceeds supported integer range"
        );
        // Failed scan must not modify the witness file.
        assert_eq!(fs::read_to_string(&wpath).unwrap(), witness_before);
    }

    #[test]
    fn next_task_number_witness_handles_clean_prefix_change_and_caches_new_prefix() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, _) = init_store_repo(&tmp, "OLD", false);
        let cfg_old = hash_blob(&repo, b"prefix: OLD\n");
        let cfg_new = hash_blob(&repo, b"prefix: NEW\n");
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_old, ".tasks.yml"),
                ("100644", "blob", &blob, "OLD-15 Old task.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "old");
        set_tasks_ref(&repo, c1);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 16);

        // Switch prefix to NEW: must miss `(c1, OLD)` and walk to root, then cache `(c2, NEW)`.
        let t2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_new, ".tasks.yml"),
                ("100644", "blob", &blob, "NEW-3 Lower new.md"),
            ],
        );
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_002, "new");
        set_tasks_ref(&repo, c2);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 16);

        let wpath = witness_file_path(&opened.common_dir);
        let text = fs::read_to_string(&wpath).unwrap();
        assert!(text.contains(&format!("{c1} OLD 15\n")));
        assert!(text.contains(&format!("{c2} NEW 15\n")));

        // Subsequent commit under NEW short-circuits on `(c2, NEW)` even with c1 & c2 removed.
        let t3 = mktree(&repo, &[("100644", "blob", &cfg_new, ".tasks.yml")]);
        let c3 = commit_tree(&repo, &t3, &[&c2.to_string()], 1_700_000_003, "new 2");
        remove_loose_object(&opened.common_dir, c1);
        remove_loose_object(&opened.common_dir, c2);
        set_tasks_ref(&repo, c3);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c3).unwrap(), 16);
    }

    #[test]
    fn next_task_number_witness_handles_force_pushed_and_divergent_histories() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-5 Base.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "base");

        let t2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-20 Old tip.md"),
            ],
        );
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_002, "old tip");

        // Cache both c1 and c2.
        set_tasks_ref(&repo, c1);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 6);

        set_tasks_ref(&repo, c2);
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 21);

        // Force-push `refs/heads/tasks` to a divergent commit off c1 with a lower number.
        let t2_alt = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-8 Rewritten.md"),
            ],
        );
        let c2_alt = commit_tree(&repo, &t2_alt, &[&c1.to_string()], 1_700_000_003, "alt");
        // Removing c1 proves the divergent tip still short-circuits at cached ancestor c1.
        remove_loose_object(&opened.common_dir, c1);
        set_tasks_ref(&repo, c2_alt);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2_alt).unwrap(), 9);

        // Force-push to a completely unrelated orphan commit.
        let t_orphan = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-3 Orphan.md"),
            ],
        );
        let c_orphan = commit_tree(&repo, &t_orphan, &[], 1_700_000_004, "orphan");
        set_tasks_ref(&repo, c_orphan);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c_orphan).unwrap(), 4);
    }

    #[test]
    fn next_task_number_witness_handles_newly_fetched_remote_tips_without_polluting_local() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-5 Base.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "base");

        let t2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-8 Local.md"),
            ],
        );
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_002, "local");
        set_tasks_ref(&repo, c2);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 9);

        // Newly fetched remote tips: r1 diverged off c1 (TASKS-25), r2 extends c2 (TASKS-15).
        let tr1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-25 Origin.md"),
            ],
        );
        let r1 = commit_tree(&repo, &tr1, &[&c1.to_string()], 1_700_000_003, "origin");
        let tr2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-15 Upstream.md"),
            ],
        );
        let r2 = commit_tree(&repo, &tr2, &[&c2.to_string()], 1_700_000_004, "upstream");

        run_git(
            &repo,
            &["update-ref", "refs/remotes/origin/tasks", &r1.to_string()],
        );
        run_git(
            &repo,
            &["update-ref", "refs/remotes/upstream/tasks", &r2.to_string()],
        );

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 26);

        let wpath = witness_file_path(&opened.common_dir);
        let text = fs::read_to_string(&wpath).unwrap();
        assert!(text.contains(&format!("{c2} TASKS 8\n")));
        assert!(text.contains(&format!("{r1} TASKS 25\n")));
        assert!(text.contains(&format!("{r2} TASKS 15\n")));

        // Delete remote refs and advance local to c3 (TASKS-9): c2's cached witness
        // must remain 8 (not polluted by r1=25) and still short-circuit.
        run_git(&repo, &["update-ref", "-d", "refs/remotes/origin/tasks"]);
        run_git(&repo, &["update-ref", "-d", "refs/remotes/upstream/tasks"]);
        let t3 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-9 Local next.md"),
            ],
        );
        let c3 = commit_tree(&repo, &t3, &[&c2.to_string()], 1_700_000_005, "local 3");
        remove_loose_object(&opened.common_dir, c2);
        set_tasks_ref(&repo, c3);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c3).unwrap(), 10);
    }

    #[test]
    fn next_task_number_witness_not_polluted_by_ledger_or_local_untracked_files() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", true);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-5 Committed.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "c1");
        let tasks_dir = repo.join("tasks");
        run_git(&tasks_dir, &["reset", "--hard", &c1.to_string()]);
        set_tasks_ref(&repo, c1);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let state_dir = repo_state_dir(&opened.common_dir);
        fs::write(state_dir.join("ledger.json"), r#"{"high_water":90}"#).unwrap();
        let untracked = tasks_dir.join("TASKS-100 Untracked.md");
        fs::write(&untracked, "# temp\n").unwrap();

        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 101);

        let wpath = witness_file_path(&opened.common_dir);
        let text = fs::read_to_string(&wpath).unwrap();
        assert!(
            text.contains(&format!("{c1} TASKS 5\n")),
            "expected pure commit max 5 in witness, got: {text:?}"
        );

        // Removing ledger and untracked file restores the pure historical max.
        fs::remove_file(state_dir.join("ledger.json")).unwrap();
        fs::remove_file(&untracked).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 6);
    }

    fn v2_witness_with_checksum(entries_section: &str) -> Vec<u8> {
        let checksum = historical_max_witness_checksum(entries_section);
        format!(
            "{HISTORICAL_MAX_WITNESS_VERSION} {HISTORICAL_MAX_WITNESS_CHECKSUM_PREFIX}{checksum}\n{entries_section}"
        )
        .into_bytes()
    }

    #[test]
    fn next_task_number_witness_recovers_from_missing_corrupt_and_oversized_files() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-14 Real.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "c1");
        set_tasks_ref(&repo, c1);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let wpath = witness_file_path(&opened.common_dir);
        let expected_clean = format_historical_max_witness(&[(c1, "TASKS".to_string(), 14)]);
        assert!(expected_clean.starts_with("v2 sha256:"));

        // 1. Missing witness file.
        let _ = fs::remove_file(&wpath);
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 15);
        assert_eq!(fs::read_to_string(&wpath).unwrap(), expected_clean);

        // 2. Corrupt, legacy unverified v1, header-invalid, and entry-invalid
        //    variants (including malformed entries with valid v2 checksums).
        let mut too_many = String::new();
        for i in 0..=HISTORICAL_MAX_WITNESS_ENTRIES {
            let _ = writeln!(too_many, "{i:040x} TASKS 1");
        }
        let valid_entry = format!("{c1} TASKS 999\n");
        let valid_checksum = historical_max_witness_checksum(&valid_entry);
        let upper_checksum = valid_checksum.to_ascii_uppercase();
        let corrupt_payloads: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"\xff\xfe\xfd".to_vec(),
            // Legacy unverified v1 payloads must be treated as cache misses.
            format!("v1\n{c1} TASKS 999\n").into_bytes(),
            format!("v1\n{c1} TASKS 14\n").into_bytes(),
            // Header / version / checksum formatting errors.
            format!("v2\n{valid_entry}").into_bytes(),
            format!("v3 sha256:{valid_checksum}\n{valid_entry}").into_bytes(),
            format!("v2 sha1:{valid_checksum}\n{valid_entry}").into_bytes(),
            format!("v2 sha256:{upper_checksum}\n{valid_entry}").into_bytes(),
            format!("v2 sha256:{}\n{valid_entry}", &valid_checksum[..63]).into_bytes(),
            format!("v2 sha256:{valid_checksum} extra\n{valid_entry}").into_bytes(),
            format!("v2 sha256:{valid_checksum}\n{c1} TASKS 999").into_bytes(),
            // Entry syntax / range / duplicate / bound errors even with valid v2 checksum.
            v2_witness_with_checksum("not-an-oid TASKS 999\n"),
            v2_witness_with_checksum(&format!("{c1} lower 999\n")),
            v2_witness_with_checksum(&format!("{c1} TASKS -5\n")),
            v2_witness_with_checksum(&format!("{c1} TASKS 01\n")),
            v2_witness_with_checksum(&format!("{c1} TASKS 99999999999999999999999999\n")),
            v2_witness_with_checksum(&format!("{c1} TASKS 999 extra\n")),
            v2_witness_with_checksum(&format!("{c1} TASKS 999\n{c1} TASKS 999\n")),
            v2_witness_with_checksum(&too_many),
        ];
        for payload in corrupt_payloads {
            fs::write(&wpath, &payload).unwrap();
            let store = TaskStore::open(&opened, &env).unwrap();
            assert_eq!(store.next_task_number_at(c1).unwrap(), 15);
            assert_eq!(fs::read_to_string(&wpath).unwrap(), expected_clean);
        }

        // 3. Oversized witness file (> HISTORICAL_MAX_WITNESS_MAX_BYTES).
        let oversized = vec![b'a'; (HISTORICAL_MAX_WITNESS_MAX_BYTES as usize) + 1024];
        fs::write(&wpath, &oversized).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 15);
        assert_eq!(fs::read_to_string(&wpath).unwrap(), expected_clean);
    }

    #[test]
    fn next_task_number_witness_rejects_modified_decimal_maximum_without_updated_checksum() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-14 Real.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "c1");
        set_tasks_ref(&repo, c1);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 15);

        let wpath = witness_file_path(&opened.common_dir);
        let original = fs::read_to_string(&wpath).unwrap();
        assert!(original.contains(&format!("{c1} TASKS 14\n")));

        // Replace the valid decimal maximum with other valid-looking decimals
        // without updating the SHA-256 checksum: each must miss and regenerate.
        for altered_max in ["999", "3", "0"] {
            let altered = original.replacen(" TASKS 14\n", &format!(" TASKS {altered_max}\n"), 1);
            assert_ne!(altered, original);
            assert!(
                parse_historical_max_witness(altered.as_bytes(), opened.repo.object_hash())
                    .is_none(),
                "modified maximum {altered_max} without updated checksum must fail integrity check"
            );
            fs::write(&wpath, &altered).unwrap();

            let store = TaskStore::open(&opened, &env).unwrap();
            assert_eq!(store.next_task_number_at(c1).unwrap(), 15);
            assert_eq!(fs::read_to_string(&wpath).unwrap(), original);
        }
    }

    #[test]
    fn next_task_number_witness_ignores_non_regular_files_and_missing_state_dir() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-14 Real.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "c1");
        set_tasks_ref(&repo, c1);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let state_dir = repo_state_dir(&opened.common_dir);
        let wpath = witness_file_path(&opened.common_dir);
        let expected_clean = format_historical_max_witness(&[(c1, "TASKS".to_string(), 14)]);

        // 1. Symlinked witness pointing to an outside forged file (even with a
        //    valid v2 checksum) must be ignored and atomically replaced with a
        //    regular file without modifying the target.
        let outside = tmp.path().join("forged-witness");
        let forged = format_historical_max_witness(&[(c1, "TASKS".to_string(), 9999)]);
        fs::write(&outside, &forged).unwrap();
        let _ = fs::remove_file(&wpath);
        symlink(&outside, &wpath).unwrap();

        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 15);
        assert!(
            fs::symlink_metadata(&wpath).unwrap().file_type().is_file(),
            "symlinked witness should be replaced by a regular file"
        );
        assert_eq!(fs::read_to_string(&wpath).unwrap(), expected_clean);
        assert_eq!(fs::read_to_string(&outside).unwrap(), forged);

        // 2. Directory at witness path is ignored fail-safely without failing the scan.
        fs::remove_file(&wpath).unwrap();
        fs::create_dir(&wpath).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 15);
        assert!(wpath.is_dir());

        // 3. Missing `<common_dir>/tasks` directory succeeds without creating it.
        fs::remove_dir_all(&state_dir).unwrap();
        assert!(!state_dir.exists());
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c1).unwrap(), 15);
        assert!(!state_dir.exists());
    }

    #[test]
    fn next_task_number_witness_enforces_entry_bound_and_retains_active_tips() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        // Create a remote tip that stays unchanged across >64 local commits.
        let t_remote = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-2 Remote.md"),
            ],
        );
        let r_tip = commit_tree(&repo, &t_remote, &[], 1_700_000_000, "remote");
        run_git(
            &repo,
            &[
                "update-ref",
                "refs/remotes/origin/tasks",
                &r_tip.to_string(),
            ],
        );

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let wpath = witness_file_path(&opened.common_dir);

        let mut parent = r_tip;
        for i in 1..=(HISTORICAL_MAX_WITNESS_ENTRIES + 8) {
            let name = format!("TASKS-{i} Ticket.md");
            let tree = mktree(
                &repo,
                &[
                    ("100644", "blob", &cfg_blob, ".tasks.yml"),
                    ("100644", "blob", &blob, &name),
                ],
            );
            let commit = commit_tree(
                &repo,
                &tree,
                &[&parent.to_string()],
                1_700_000_000 + i as i64,
                &format!("c{i}"),
            );
            set_tasks_ref(&repo, commit);
            let store = TaskStore::open(&opened, &env).unwrap();
            let expected_next = i.max(2) + 1;
            assert_eq!(store.next_task_number_at(commit).unwrap(), expected_next);
            parent = commit;
        }

        let text = fs::read_to_string(&wpath).unwrap();
        assert!(text.starts_with("v2 sha256:"));
        let data_lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(data_lines.len(), HISTORICAL_MAX_WITNESS_ENTRIES);
        assert!(text.len() <= HISTORICAL_MAX_WITNESS_MAX_BYTES as usize);
        // Both the active remote tip and the latest local tip remain retained.
        assert!(
            data_lines.contains(&format!("{r_tip} TASKS 2").as_str()),
            "active remote tip should not be evicted"
        );
        let expected_latest = format!("{parent} TASKS {}", HISTORICAL_MAX_WITNESS_ENTRIES + 8);
        assert_eq!(data_lines.last().copied(), Some(expected_latest.as_str()));
    }

    #[test]
    fn next_task_number_witness_bypasses_cache_when_commit_replacement_added_and_removed() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-5 Base.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "c1");

        let t2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-12 Tip.md"),
            ],
        );
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_002, "c2");
        set_tasks_ref(&repo, c2);

        // Open 1 (no replacements): warms the witness for c2 -> 12.
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 13);

        let wpath = witness_file_path(&opened.common_dir);
        let witness_before = fs::read_to_string(&wpath).unwrap();
        assert!(witness_before.contains(&format!("{c2} TASKS 12\n")));

        // Add replacement ref for ancestor c1 introducing TASKS-40.
        let t1_high = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-40 Replaced.md"),
            ],
        );
        let c1_high = commit_tree(&repo, &t1_high, &[], 1_700_000_003, "c1 replaced");
        let replace_ref = format!("refs/replace/{c1}");
        run_git(&repo, &["update-ref", &replace_ref, &c1_high.to_string()]);

        // Open 2 (replacement active): must bypass cached c2 -> 12, cold-scan
        // to 40, and leave the unreplaced witness file untouched.
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        assert!(has_active_object_replacements(&opened));
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 41);
        assert_eq!(fs::read_to_string(&wpath).unwrap(), witness_before);

        // Remove replacement ref and reopen: unreplaced view returns 13 and
        // retains the valid unreplaced witness.
        run_git(&repo, &["update-ref", "-d", &replace_ref]);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        assert!(!has_active_object_replacements(&opened));
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 13);
        assert_eq!(fs::read_to_string(&wpath).unwrap(), witness_before);
    }

    #[test]
    fn next_task_number_witness_does_not_persist_under_replacement_so_removal_sees_true_max() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        // Real history has TASKS-40 in c1, but a replacement hides it with TASKS-5.
        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-40 Retired.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "c1");

        let t2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-12 Tip.md"),
            ],
        );
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_002, "c2");
        set_tasks_ref(&repo, c2);

        let t1_low = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-5 Lower.md"),
            ],
        );
        let c1_low = commit_tree(&repo, &t1_low, &[], 1_700_000_003, "c1 low");
        let replace_ref = format!("refs/replace/{c1}");
        run_git(&repo, &["update-ref", &replace_ref, &c1_low.to_string()]);

        // Open 1 (replacement active, no prior witness): cold-scans replaced
        // view to 12 without persisting a witness file.
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let wpath = witness_file_path(&opened.common_dir);
        let _ = fs::remove_file(&wpath);
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 13);
        assert!(
            !wpath.exists(),
            "witness must not be persisted while object replacements are active"
        );

        // Open 2 (replacement removed): must cold-scan real history and return
        // 41 instead of reusing retired numbers 13..40, then persist c2 -> 40.
        run_git(&repo, &["update-ref", "-d", &replace_ref]);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 41);
        let persisted = fs::read_to_string(&wpath).unwrap();
        assert!(persisted.contains(&format!("{c2} TASKS 40\n")));
    }

    #[test]
    fn next_task_number_witness_bypasses_cache_for_tree_replacement_and_preserves_overflow() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-5 Base.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "c1");

        let t2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-12 Tip.md"),
            ],
        );
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_002, "c2");
        set_tasks_ref(&repo, c2);

        // Warm witness under unreplaced view.
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 13);
        let wpath = witness_file_path(&opened.common_dir);
        let witness_before = fs::read_to_string(&wpath).unwrap();

        // Replace tree t1 with a tree containing TASKS-75.
        let t1_high = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-75 TreeReplaced.md"),
            ],
        );
        let replace_ref = format!("refs/replace/{t1}");
        run_git(&repo, &["update-ref", &replace_ref, &t1_high]);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 76);
        assert_eq!(fs::read_to_string(&wpath).unwrap(), witness_before);

        // Replace tree t1 with an overflowing current-prefix ticket: cold-scan
        // overflow semantics must still fire instead of hitting cached c2 -> 12.
        let t1_overflow = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                (
                    "100644",
                    "blob",
                    &blob,
                    "TASKS-99999999999999999999999999 Overflow.md",
                ),
            ],
        );
        run_git(&repo, &["update-ref", &replace_ref, &t1_overflow]);

        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        let err = store.next_task_number_at(c2).unwrap_err();
        assert_eq!(
            err,
            "TASKS-99999999999999999999999999 Overflow.md: ticket number exceeds supported integer range"
        );
        assert_eq!(fs::read_to_string(&wpath).unwrap(), witness_before);

        // Removing the tree replacement restores the unreplaced view.
        run_git(&repo, &["update-ref", "-d", &replace_ref]);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 13);
    }

    #[test]
    fn next_task_number_witness_follows_effective_use_replace_refs_setting() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg_blob) = init_store_repo(&tmp, "TASKS", false);
        let blob = hash_blob(&repo, b"# ticket\n");
        let env = clean_env(&home);

        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-5 Base.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_001, "c1");

        let t2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-12 Tip.md"),
            ],
        );
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_002, "c2");
        set_tasks_ref(&repo, c2);

        let t1_high = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg_blob, ".tasks.yml"),
                ("100644", "blob", &blob, "TASKS-40 Replaced.md"),
            ],
        );
        let c1_high = commit_tree(&repo, &t1_high, &[], 1_700_000_003, "c1 replaced");
        run_git(
            &repo,
            &[
                "update-ref",
                &format!("refs/replace/{c1}"),
                &c1_high.to_string(),
            ],
        );

        // With core.useReplaceRefs = false, gix ignores refs/replace/*, so the
        // effective object store view is unreplaced and witness caching applies.
        run_git(&repo, &["config", "core.useReplaceRefs", "false"]);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        assert!(!has_active_object_replacements(&opened));
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 13);

        let wpath = witness_file_path(&opened.common_dir);
        let witness_text = fs::read_to_string(&wpath).unwrap();
        assert!(witness_text.contains(&format!("{c2} TASKS 12\n")));

        // Re-enabling replace refs across a repo reopen activates the
        // replacement and bypasses the cached witness.
        run_git(&repo, &["config", "--unset", "core.useReplaceRefs"]);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        assert!(has_active_object_replacements(&opened));
        let store = TaskStore::open(&opened, &env).unwrap();
        assert_eq!(store.next_task_number_at(c2).unwrap(), 41);
    }
}
