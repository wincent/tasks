use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::discovery::OpenedRepository;
use crate::inspect::{reference_exact, tree_at};
use crate::state::StateLock;
use crate::transactions::SignatureEnv;

use super::commit::{CommitSpec, TreeLookupCache, UpsertItem};
use super::scan::BatchTicketReader;
use super::{
    BRANCH, Task, TaskStore, archive_bucket, format_id, metadata_lock_path, parse_ticket_base,
};

/// Snapshot of one task planned for `tasks archive --query` confirmation.
#[derive(Debug, Clone)]
pub struct PlannedArchiveTicket {
    pub task: Task,
    pub entry: (u32, gix::ObjectId),
    pub updated_unix: Option<i64>,
}

/// Verified in-memory snapshot produced during `tasks archive --query` preview
/// and revalidated under the metadata lock (`<common_dir>/tasks/lock`) before committing.
#[derive(Debug, Clone)]
pub struct ArchivePlan {
    pub tickets: Vec<PlannedArchiveTicket>,
}

impl<'a> TaskStore<'a> {
    /// Scan unarchived candidates for `tasks archive --query`, ensuring that no
    /// committed root task is missing from the checked-out `tasks/` worktree.
    pub fn scan_archive_candidates(&self) -> Result<Vec<Task>, String> {
        let tasks = self.scan(false, false)?;
        if !self.checked_out {
            return Ok(tasks);
        }
        let present: HashSet<String> = tasks.iter().map(|t| self.relative_path(t)).collect();
        for entry in tree_at(self.opened, self.head_id, None)? {
            if let Some((pref, _, _)) = parse_ticket_base(&entry.name) {
                if pref == self.config.prefix && !present.contains(&entry.name) {
                    return Err(format!(
                        "{} is missing from the shared checkout; restore it before retrying",
                        entry.name
                    ));
                }
            }
        }
        Ok(tasks)
    }

    /// Verify all query-selected archive candidates are committed and unchanged
    /// before prompting the user for confirmation.
    pub fn plan_archive(
        &self,
        selected: &[Task],
        updates: &HashMap<usize, i64>,
    ) -> Result<ArchivePlan, String> {
        let head_tree = self
            .opened
            .repo
            .find_commit(self.head_id)
            .map_err(|e| format!("read tasks head: {e}"))?
            .tree_id()
            .map_err(|e| format!("read tasks tree: {e}"))?
            .detach();
        let mut tree_cache = TreeLookupCache::new(self.opened);
        let mut reader = BatchTicketReader::new(self, selected.iter().map(|t| t.number));
        let mut tickets = Vec::with_capacity(selected.len());
        for task in selected {
            let rel = self.relative_path(task);
            let Some(entry) = tree_cache.lookup(head_tree, &rel)? else {
                return Err(format!(
                    "{}: cannot preview an uncommitted or missing archive source",
                    task.id()
                ));
            };
            let current = reader.read(task.number)?;
            if current.archived {
                return Err(format!("{} is already archived", task.id()));
            }
            if current.path != task.path {
                return Err(format!(
                    "{} changed since archive selection; retry",
                    task.id()
                ));
            }
            tickets.push(PlannedArchiveTicket {
                task: current,
                entry,
                updated_unix: updates.get(&task.number).copied(),
            });
        }
        let cur_head = reference_exact(self.opened, BRANCH)?.id;
        if cur_head != Some(self.head_id) {
            return Err("tasks changed during archive preview; retry".to_string());
        }
        Ok(ArchivePlan { tickets })
    }

    /// Revalidate a confirmed `ArchivePlan` under the metadata lock and archive
    /// all planned tasks in a single atomic commit (`chore: archive <N> selected tasks`).
    pub fn archive_planned_tasks(
        &mut self,
        plan: &ArchivePlan,
        sig_env: &SignatureEnv,
    ) -> Result<Vec<Task>, String> {
        if plan.tickets.is_empty() {
            return Ok(Vec::new());
        }
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;

        let (fresh, validated_wt) = Self::open_with_checkout(self.opened, self.env)?;
        let prefix_changed = fresh.config.prefix != self.config.prefix
            || plan
                .tickets
                .iter()
                .any(|p| p.task.prefix() != fresh.config.prefix);
        self.head_id = fresh.head_id;
        self.config = fresh.config;
        self.checked_out = fresh.checked_out;
        if prefix_changed {
            return Err("task configuration changed since archive selection; retry".to_string());
        }
        let cur_head = self.head_id;
        let cur_tree = self
            .opened
            .repo
            .find_commit(cur_head)
            .map_err(|e| format!("read tasks head: {e}"))?
            .tree_id()
            .map_err(|e| format!("read tasks tree: {e}"))?
            .detach();

        let mut tree_cache = TreeLookupCache::new(self.opened);
        let mut reader = BatchTicketReader::new(self, plan.tickets.iter().map(|p| p.task.number));
        let mut selected = Vec::with_capacity(plan.tickets.len());
        let mut need_history = Vec::new();
        for planned in &plan.tickets {
            let current = reader.read(planned.task.number)?;
            if current.archived
                || current.path != planned.task.path
                || current.content != planned.task.content
            {
                return Err(format!(
                    "{} changed since archive selection; retry",
                    planned.task.id()
                ));
            }
            let rel = self.relative_path(&current);
            let entry = tree_cache.lookup(cur_tree, &rel)?;
            if entry != Some(planned.entry) {
                return Err(format!(
                    "{} changed since archive selection; retry",
                    planned.task.id()
                ));
            }
            if planned.updated_unix.is_some() {
                need_history.push(current.number);
            }
            selected.push(current);
        }
        if !need_history.is_empty() {
            let latest = self.task_history(cur_head).last_updates(&need_history)?;
            for planned in &plan.tickets {
                if let Some(want_ts) = planned.updated_unix {
                    let got_ts = latest.get(&planned.task.number).map(|u| u.unix_secs);
                    if got_ts != Some(want_ts) {
                        return Err(format!(
                            "{} changed since archive selection; retry",
                            planned.task.id()
                        ));
                    }
                }
            }
        }
        let msg = format!("chore: archive {} selected tasks", selected.len());
        self.move_selected_locked(selected, true, &msg, validated_wt, sig_env)
    }

    /// Archive or unarchive one or more task numbers in a single atomic commit.
    /// Preserves `self.config.prefix` as the caller's expected ticket namespace
    /// and rejects a concurrent prefix change instead of rebinding the numbers
    /// to different tickets.
    pub fn move_tasks(
        &mut self,
        numbers: &[usize],
        archive: bool,
        sig_env: &SignatureEnv,
    ) -> Result<Vec<Task>, String> {
        if numbers.is_empty() {
            return Ok(Vec::new());
        }
        let mut seen = HashSet::with_capacity(numbers.len());
        for &n in numbers {
            if !seen.insert(n) {
                return Err(format!(
                    "duplicate task number: {}",
                    format_id(&self.config.prefix, n)
                ));
            }
        }
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;

        let (fresh, validated_wt) = Self::open_with_checkout(self.opened, self.env)?;
        if fresh.config.prefix != self.config.prefix {
            let action = if archive { "archive" } else { "unarchive" };
            return Err(format!(
                "task configuration changed since {action} selection; retry"
            ));
        }
        self.head_id = fresh.head_id;
        self.config = fresh.config;
        self.checked_out = fresh.checked_out;

        let mut reader = BatchTicketReader::new(self, numbers.iter().copied());
        let mut selected = Vec::with_capacity(numbers.len());
        for &n in numbers {
            let t = reader.read(n)?;
            if archive && t.archived {
                return Err(format!("{} is already archived", t.id()));
            }
            if !archive && !t.archived {
                return Err(format!("{} is not archived", t.id()));
            }
            selected.push(t);
        }
        let action = if archive { "archive" } else { "unarchive" };
        let msg = if selected.len() == 1 {
            format!("chore: {action} {}", selected[0].id())
        } else {
            format!("chore: {action} {} selected tasks", selected.len())
        };
        self.move_selected_locked(selected, archive, &msg, validated_wt, sig_env)
    }

    fn move_selected_locked(
        &mut self,
        selected: Vec<Task>,
        archive: bool,
        message: &str,
        validated_wt: Option<Box<OpenedRepository>>,
        sig_env: &SignatureEnv,
    ) -> Result<Vec<Task>, String> {
        let mut seen = HashSet::with_capacity(selected.len());
        for t in &selected {
            if !seen.insert(t.number) {
                return Err(format!("duplicate task number: {}", t.id()));
            }
        }
        let mut upserts_owned: Vec<(String, Vec<u8>)> = Vec::with_capacity(selected.len());
        let mut deletes_owned: Vec<String> = Vec::with_capacity(selected.len());
        let mut moves: Vec<(usize, String, String, bool)> = Vec::with_capacity(selected.len());
        let mut moved: Vec<Task> = Vec::with_capacity(selected.len());

        for mut t in selected {
            let src = self.relative_path(&t);
            let base = src.rsplit('/').next().unwrap_or(&src).to_owned();
            let dst = if archive {
                format!("{}/{base}", archive_bucket(t.number))
            } else {
                base
            };
            deletes_owned.push(src.clone());
            upserts_owned.push((dst.clone(), t.content.as_bytes().to_vec()));
            moves.push((t.number, src, dst.clone(), archive));
            t.archived = archive;
            t.path = self.worktree_path.join(&dst).to_string_lossy().into_owned();
            moved.push(t);
        }

        let upsert_items: Vec<UpsertItem<'_>> = upserts_owned
            .iter()
            .map(|(p, b)| UpsertItem {
                path: p.as_str(),
                bytes: b.as_slice(),
                mode: 0o100644,
                blob_id: None,
                create_only: true,
            })
            .collect();
        let del_refs: Vec<&str> = deletes_owned.iter().map(String::as_str).collect();
        self.commit_spec_locked_with_checkout(
            CommitSpec {
                upserts: upsert_items,
                deletes: del_refs,
                message,
                require_exact_head: true,
                bootstrap_checkout: true,
                rename: None,
                moves,
            },
            validated_wt,
            sig_env,
        )?;
        Ok(moved)
    }
}
