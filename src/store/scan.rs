use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::history::{TreeEntry, tree_ticket_entries};
use crate::inspect::{tree_at, tree_at_optional};
use crate::safe_fs::{SafeFsError, open_regular_file};

use super::{
    ARCHIVE_DIR, ARTIFACT_STORAGE, Task, TaskHistory, TaskStore, archive_bucket,
    decode_filename_title, format_id, in_ticket_location, parse_decimal_number, parse_status,
    parse_task_record, parse_ticket_base_raw, parse_title_header, valid_archive_bucket,
    valid_filename_title,
};

/// Result of a store scan that accumulates structural and per-ticket errors
/// alongside all valid tasks (matching Go `Store.ScanSummaries`).
#[derive(Debug, Clone)]
pub struct ScanResult {
    pub tasks: Vec<Task>,
    pub errors: Vec<String>,
}

impl ScanResult {
    pub fn joined_error(&self) -> Option<String> {
        if self.errors.is_empty() {
            None
        } else {
            Some(self.errors.join("\n"))
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TaskEntry {
    /// Repository-relative path with `/` separators (e.g. `TEST-1 Foo.md` or `archive/0/TEST-1 Foo.md`).
    pub name: String,
    /// Committed tree entry when read from Git (prospective mode or committed lookup).
    pub tree: Option<TreeEntry>,
    /// True iff the entry is a real directory (`0o040000` in Git, or non-symlink directory on disk).
    pub directory: bool,
    /// True if the entry's raw filename on disk was not valid UTF-8.
    pub invalid_utf8: bool,
}

struct ScanSlot {
    entry: TaskEntry,
    number: usize,
    path: PathBuf,
    id: String,
    base: String,
    archived: bool,
}

struct ScanSkeleton {
    slots: Vec<ScanSlot>,
    failures: Vec<String>,
}

impl<'a> TaskStore<'a> {
    fn committed_rev(&self) -> Option<gix::ObjectId> {
        if self.checked_out {
            None
        } else {
            Some(self.head_id)
        }
    }

    /// Read one literal directory from the live checkout (`committed_rev == None`)
    /// or from a committed revision (`committed_rev == Some(rev)`).
    /// A missing subdirectory returns an empty vector; an obstructed directory fails.
    pub(crate) fn entries(
        &self,
        dir: &str,
        committed_rev: Option<gix::ObjectId>,
    ) -> Result<Vec<TaskEntry>, String> {
        if let Some(rev) = committed_rev {
            let tree_entries = if dir.is_empty() {
                tree_at(self.opened, rev, None)?
            } else {
                match tree_at_optional(self.opened, rev, Some(dir))? {
                    Some(entries) => entries,
                    None => return Ok(Vec::new()),
                }
            };
            Ok(tree_entries
                .into_iter()
                .map(|entry| {
                    let name = if dir.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{dir}/{}", entry.name)
                    };
                    let directory = entry.mode == 0o040000;
                    let invalid_utf8 = entry.invalid_utf8;
                    TaskEntry {
                        name,
                        tree: Some(entry),
                        directory,
                        invalid_utf8,
                    }
                })
                .collect())
        } else {
            self.read_filesystem_entries(dir, true)
        }
    }

    fn read_filesystem_entries(
        &self,
        dir: &str,
        sort_entries: bool,
    ) -> Result<Vec<TaskEntry>, String> {
        if !dir.is_empty() && !metadata_parents(&self.worktree_path, dir, "archive")? {
            return Ok(Vec::new());
        }
        let full = if dir.is_empty() {
            self.worktree_path.clone()
        } else {
            self.worktree_path.join(dir)
        };
        let rd = match fs::read_dir(&full) {
            Ok(rd) => rd,
            Err(e) if !dir.is_empty() && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(e) => return Err(format!("read directory {}: {e}", full.display())),
        };
        let mut raw_entries = Vec::new();
        for item in rd {
            let item = item.map_err(|e| format!("read directory {}: {e}", full.display()))?;
            let ft = item
                .file_type()
                .map_err(|e| format!("inspect directory entry {}: {e}", item.path().display()))?;
            raw_entries.push((item.file_name(), ft.is_dir()));
        }
        if sort_entries {
            raw_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        }
        let mut result = Vec::with_capacity(raw_entries.len());
        for (os_name, directory) in raw_entries {
            let (base, invalid_utf8) = match os_name.to_str() {
                Some(s) => (s.to_owned(), false),
                None => (os_name.to_string_lossy().into_owned(), true),
            };
            let name = if dir.is_empty() {
                base
            } else {
                format!("{dir}/{base}")
            };
            result.push(TaskEntry {
                name,
                tree: None,
                directory,
                invalid_utf8,
            });
        }
        Ok(result)
    }

    fn read_filesystem_ticket_entries(
        &self,
        dir: &str,
        number: usize,
    ) -> Result<Vec<TaskEntry>, String> {
        if !dir.is_empty() && !metadata_parents(&self.worktree_path, dir, "archive")? {
            return Ok(Vec::new());
        }
        let full = if dir.is_empty() {
            self.worktree_path.clone()
        } else {
            self.worktree_path.join(dir)
        };
        let rd = match fs::read_dir(&full) {
            Ok(rd) => rd,
            Err(e) if !dir.is_empty() && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(e) => return Err(format!("read directory {}: {e}", full.display())),
        };
        let prefix = format!("{} ", format_id(&self.config.prefix, number));
        let mut result = Vec::new();
        for item in rd {
            let item = item.map_err(|e| format!("read directory {}: {e}", full.display()))?;
            let os_name = item.file_name();
            let raw_bytes = os_name.as_bytes();
            if !raw_bytes.starts_with(prefix.as_bytes()) || !raw_bytes.ends_with(b".md") {
                continue;
            }
            let (base, invalid_utf8) = match os_name.to_str() {
                Some(s) => (s.to_owned(), false),
                None => (os_name.to_string_lossy().into_owned(), true),
            };
            if invalid_utf8 {
                let name = if dir.is_empty() {
                    base
                } else {
                    format!("{dir}/{base}")
                };
                result.push(TaskEntry {
                    name,
                    tree: None,
                    directory: false,
                    invalid_utf8: true,
                });
                continue;
            }
            if let Some((p, digits, _)) = parse_ticket_base_raw(&base) {
                if p == self.config.prefix && parse_decimal_number(digits).ok() == Some(number) {
                    let name = if dir.is_empty() {
                        base
                    } else {
                        format!("{dir}/{base}")
                    };
                    result.push(TaskEntry {
                        name,
                        tree: None,
                        directory: false,
                        invalid_utf8: false,
                    });
                }
            }
        }
        Ok(result)
    }

    fn committed_ticket_entries(
        &self,
        revision: gix::ObjectId,
        number: usize,
        include_archived: bool,
    ) -> Result<Vec<TaskEntry>, String> {
        let bucket = if include_archived {
            archive_bucket(number)
        } else {
            String::new()
        };
        let prefix = format!("{} ", format_id(&self.config.prefix, number));
        let entries = tree_ticket_entries(self.opened, revision, &bucket, &prefix)?;
        let mut result = Vec::with_capacity(entries.len());
        for entry in entries {
            let base = entry.name.rsplit('/').next().unwrap_or(&entry.name);
            let directory = entry.mode == 0o040000;
            if entry.invalid_utf8 {
                let mut te = entry.clone();
                te.name = base.to_owned();
                result.push(TaskEntry {
                    name: entry.name,
                    tree: Some(te),
                    directory,
                    invalid_utf8: true,
                });
                continue;
            }
            let Some((p, digits, _)) = parse_ticket_base_raw(base) else {
                continue;
            };
            if p != self.config.prefix || parse_decimal_number(digits).ok() != Some(number) {
                continue;
            }
            let mut te = entry.clone();
            te.name = base.to_owned();
            result.push(TaskEntry {
                name: entry.name,
                tree: Some(te),
                directory,
                invalid_utf8: false,
            });
        }
        Ok(result)
    }

    pub(super) fn archive_entries(
        &self,
        committed_rev: Option<gix::ObjectId>,
    ) -> (Vec<TaskEntry>, Vec<String>) {
        let buckets = match self.entries(ARCHIVE_DIR, committed_rev) {
            Ok(b) => b,
            Err(e) => return (Vec::new(), vec![e]),
        };
        let mut result = Vec::new();
        let mut failures = Vec::new();
        for bucket in buckets {
            let base = bucket.name.rsplit('/').next().unwrap_or(&bucket.name);
            if base.starts_with('.') {
                continue;
            }
            if bucket.invalid_utf8 || !valid_archive_bucket(&bucket.name) || !bucket.directory {
                failures.push(format!(
                    "{}: expected an archive bucket directory",
                    self.worktree_path.join(&bucket.name).display()
                ));
                continue;
            }
            match self.entries(&bucket.name, committed_rev) {
                Ok(entries) => result.extend(entries),
                Err(e) => failures.push(e),
            }
        }
        (result, failures)
    }

    fn read_task_entry(&self, entry: &TaskEntry, committed: bool) -> Result<Vec<u8>, String> {
        let data = if !committed {
            let full = self.worktree_path.join(&entry.name);
            let (mut file, _) = open_regular_file(&full, true).map_err(|e| match e {
                SafeFsError::NotFound => "task disappeared while reading".to_string(),
                SafeFsError::NotRegularFile => "task must be a regular file".to_string(),
                SafeFsError::TooLarge(limit) => {
                    format!("file exceeds maximum size of {limit} bytes")
                }
                SafeFsError::Io(io_err) => io_err.to_string(),
            })?;
            let mut buf = Vec::new();
            file.read_to_end(&mut buf).map_err(|e| e.to_string())?;
            buf
        } else {
            let Some(ref tree) = entry.tree else {
                return Err("missing committed tree entry".to_string());
            };
            if tree.mode != 0o100644 && tree.mode != 0o100755 {
                return Err("task must be a regular file".to_string());
            }
            self.opened
                .repo
                .find_blob(tree.id)
                .map_err(|e| e.to_string())?
                .detach()
                .data
        };
        if std::str::from_utf8(&data).is_err() {
            return Err("task must be UTF-8".to_string());
        }
        Ok(data)
    }

    fn build_scan_skeleton(
        &self,
        entries: Vec<TaskEntry>,
        mut failures: Vec<String>,
    ) -> ScanSkeleton {
        let mut slots = Vec::with_capacity(entries.len());
        let mut seen: HashMap<usize, String> = HashMap::with_capacity(entries.len());
        let mut duplicates: HashSet<usize> = HashSet::new();

        for entry in entries {
            let base = entry.name.rsplit('/').next().unwrap_or(&entry.name);
            if base.starts_with('.')
                || (entry.directory
                    && (entry.name == ARTIFACT_STORAGE || entry.name == ARCHIVE_DIR))
            {
                continue;
            }
            let path = self.worktree_path.join(&entry.name);
            let path_disp = path.display().to_string();
            if entry.invalid_utf8 {
                if let Some((prefix, _, _)) = parse_ticket_base_raw(base) {
                    if prefix == self.config.prefix {
                        failures.push(format!("{path_disp}: invalid task title"));
                        continue;
                    }
                }
                failures.push(format!(
                    "{path_disp}: expected '{}-<positive number> <title>.md'",
                    self.config.prefix
                ));
                continue;
            }
            let Some((prefix, digits, raw_title)) = parse_ticket_base_raw(base) else {
                failures.push(format!(
                    "{path_disp}: expected '{}-<positive number> <title>.md'",
                    self.config.prefix
                ));
                continue;
            };
            if prefix != self.config.prefix {
                failures.push(format!(
                    "{path_disp}: expected '{}-<positive number> <title>.md'",
                    self.config.prefix
                ));
                continue;
            }
            let n = match parse_decimal_number(digits) {
                Ok(n) => n,
                Err(e) => {
                    failures.push(e);
                    continue;
                }
            };
            let archived = entry.name != base;
            if !in_ticket_location(&entry.name, n) {
                failures.push(format!(
                    "{path_disp}: expected archive bucket {}",
                    archive_bucket(n)
                ));
                continue;
            }
            if let Some(previous) = seen.get(&n) {
                duplicates.insert(n);
                failures.push(format!(
                    "{path_disp}: duplicate {} (also {previous})",
                    format_id(&self.config.prefix, n)
                ));
                continue;
            }
            seen.insert(n, path_disp.clone());
            if !valid_filename_title(raw_title) {
                failures.push(format!("{path_disp}: invalid task title"));
                continue;
            }
            let id = format_id(&self.config.prefix, n);
            let base_owned = base.to_owned();
            slots.push(ScanSlot {
                entry,
                number: n,
                path,
                id,
                base: base_owned,
                archived,
            });
        }

        // Neither side of an ambiguous ticket number is authoritative, including
        // when a caller elects to display partial results alongside scan errors.
        if !duplicates.is_empty() {
            slots.retain(|slot| !duplicates.contains(&slot.number));
        }
        slots.sort_by_key(|slot| slot.number);
        ScanSkeleton { slots, failures }
    }

    /// Single-pass validation of all active + archived tasks (filenames, headings,
    /// statuses, topics, UTF-8, merge conflict markers, duplicate ticket numbers,
    /// structural layout, archive buckets).
    /// Collects all validation errors across the store (matching Go `tasks check`).
    pub fn check_all_tasks(&self) -> Result<usize, String> {
        let tasks = self.scan(true, false)?;
        Ok(tasks.len())
    }

    /// Scan active (and optionally archived) tasks from the live `tasks/` worktree
    /// when checked out (or from committed `refs/heads/tasks` in prospective mode),
    /// accumulating structural and per-ticket errors alongside valid tasks sorted
    /// by ascending ticket number (matching Go `Store.ScanSummaries`).
    pub fn scan_with_errors(
        &self,
        include_archived: bool,
        include_content: bool,
    ) -> Result<ScanResult, String> {
        let committed_rev = self.committed_rev();
        let mut entries = self.entries("", committed_rev)?;
        let mut failures = Vec::new();
        if include_archived {
            let (archived, arch_errs) = self.archive_entries(committed_rev);
            entries.extend(archived);
            failures.extend(arch_errs);
        }

        let skeleton = self.build_scan_skeleton(entries, failures);
        let mut tasks = Vec::with_capacity(skeleton.slots.len());
        let mut errors = skeleton.failures;
        let committed = committed_rev.is_some();

        for slot in skeleton.slots {
            let data = match self.read_task_entry(&slot.entry, committed) {
                Ok(d) => d,
                Err(e) => {
                    errors.push(format!("{}: {e}", slot.path.display()));
                    continue;
                }
            };
            let text = match String::from_utf8(data) {
                Ok(s) => s,
                Err(_) => {
                    errors.push(format!("{}: task must be UTF-8", slot.path.display()));
                    continue;
                }
            };
            let (title, status) = match parse_task_record(&text, &slot.id, &slot.base) {
                Ok(parsed) => parsed,
                Err(e) => {
                    errors.push(format!("{}: {e}", slot.path.display()));
                    continue;
                }
            };
            tasks.push(Task {
                number: slot.number,
                title,
                status,
                path: slot.path.to_string_lossy().into_owned(),
                archived: slot.archived,
                content: if include_content { text } else { String::new() },
                activity: Vec::new(),
            });
        }

        Ok(ScanResult { tasks, errors })
    }

    /// Scan active (and optionally archived) tasks, failing if any structural or
    /// ticket validation error is encountered. Returns tasks sorted by ascending
    /// ticket number.
    pub fn scan(&self, include_archived: bool, include_content: bool) -> Result<Vec<Task>, String> {
        let result = self.scan_with_errors(include_archived, include_content)?;
        if let Some(err) = result.joined_error() {
            return Err(err);
        }
        Ok(result.tasks)
    }

    fn read_inner_opt(
        &self,
        number: usize,
        include_archived: bool,
        for_display: bool,
        strict_parse: bool,
    ) -> Result<Option<Task>, String> {
        let id = format_id(&self.config.prefix, number);
        let selected = if !self.checked_out {
            self.committed_ticket_entries(self.head_id, number, include_archived)?
        } else {
            let mut found = self.read_filesystem_ticket_entries("", number)?;
            if include_archived {
                let bucket = archive_bucket(number);
                found.extend(self.read_filesystem_ticket_entries(&bucket, number)?);
            }
            found
        };

        let mut missing: Option<String> = None;
        if self.checked_out && (!for_display || selected.is_empty()) {
            let committed =
                self.committed_ticket_entries(self.head_id, number, include_archived)?;
            for entry in committed {
                if !selected.iter().any(|other| other.name == entry.name) {
                    missing = Some(entry.name);
                }
            }
        }

        if selected.len() > 1 {
            return Err(format!(
                "expected one {id} task in the shared store; found {}",
                selected.len()
            ));
        }
        if !selected.is_empty() {
            if let Some(miss) = missing {
                return Err(format!(
                    "ambiguous {id}: {miss} is committed but missing from the shared checkout"
                ));
            }
        } else if let Some(miss) = missing {
            return Err(format!(
                "{miss} is missing from the shared checkout; restore it before retrying"
            ));
        } else {
            return Ok(None);
        }

        let entry = &selected[0];
        let full_path = self.worktree_path.join(&entry.name);
        let full_disp = full_path.display();
        let base = entry.name.rsplit('/').next().unwrap_or(&entry.name);
        if entry.invalid_utf8 {
            return Err(format!("{full_disp}: invalid task title"));
        }
        let Some((_, _, raw_title)) = parse_ticket_base_raw(base) else {
            return Err(format!("{full_disp}: invalid task title"));
        };
        if !valid_filename_title(raw_title) {
            return Err(format!("{full_disp}: invalid task title"));
        }

        let data = self
            .read_task_entry(entry, !self.checked_out)
            .map_err(|e| format!("{full_disp}: {e}"))?;
        let text =
            String::from_utf8(data).map_err(|_| format!("{full_disp}: task must be UTF-8"))?;

        let (title, status) = if strict_parse {
            parse_task_record(&text, &id, base).map_err(|e| format!("{full_disp}: {e}"))?
        } else {
            let title =
                parse_title_header(&text, &id).unwrap_or_else(|_| decode_filename_title(raw_title));
            let status = parse_status(&text).unwrap_or_default();
            (title, status)
        };

        Ok(Some(Task {
            number,
            title,
            status,
            path: full_path.to_string_lossy().into_owned(),
            archived: entry.name.contains('/'),
            content: text,
            activity: Vec::new(),
        }))
    }

    fn read_inner(
        &self,
        number: usize,
        include_archived: bool,
        for_display: bool,
        strict_parse: bool,
    ) -> Result<Task, String> {
        match self.read_inner_opt(number, include_archived, for_display, strict_parse)? {
            Some(task) => Ok(task),
            None => {
                let id = format_id(&self.config.prefix, number);
                Err(format!(
                    "expected one {id} task in the shared store; found 0: task not found"
                ))
            }
        }
    }

    /// Read a single ticket by number (searches active root + canonical archive bucket),
    /// returning `Ok(None)` ONLY when no ticket exists (`TaskNotFound`). Malformed,
    /// unreadable, duplicate, or missing-committed tickets return `Err`.
    pub fn read_optional(&self, number: usize) -> Result<Option<Task>, String> {
        self.read_inner_opt(number, true, false, false)
    }

    /// Read a single ticket by number (searches active root + canonical archive bucket),
    /// enforcing strict record parsing (`parse_task_record`) and missing-committed checks.
    pub fn read(&self, number: usize) -> Result<Task, String> {
        self.read_inner(number, true, false, true)
    }

    /// Read a single ticket by number (including archived) without rejecting
    /// heading/filename mismatches (matching Go `Store.Read`). Still enforces
    /// uniqueness, missing-committed checks, regular-file, and UTF-8 rules.
    pub fn read_any(&self, number: usize) -> Result<Task, String> {
        self.read_inner(number, true, false, false)
    }

    /// Read a single unarchived ticket by number without rejecting
    /// heading/filename mismatches (matching Go `Store.ReadWorking`).
    /// Rejects archived tasks with `{id} is archived; run 'tasks unarchive {id}' first`.
    pub fn read_working(&self, number: usize) -> Result<Task, String> {
        let task = self.read_any(number)?;
        if task.archived {
            return Err(format!(
                "{} is archived; run 'tasks unarchive {}' first",
                task.id(),
                task.id()
            ));
        }
        Ok(task)
    }

    /// Read a single ticket for display (regular-file + UTF-8 + uniqueness checks only,
    /// without `parse_task_record` status/heading/conflict rejection).
    pub fn read_for_display(&self, number: usize) -> Result<Task, String> {
        self.read_inner(number, true, true, false)
    }

    /// Read the highest-numbered unarchived task for display by scanning root
    /// entry names without reading all blobs, then delegating to display read
    /// with `include_archived = false`.
    pub fn read_latest(&self) -> Result<Task, String> {
        let entries = self.entries("", self.committed_rev())?;
        let mut latest = 0usize;
        for entry in &entries {
            if let Some((prefix, digits, _)) = parse_ticket_base_raw(&entry.name) {
                if prefix != self.config.prefix {
                    continue;
                }
                let n = parse_decimal_number(digits)?;
                if n > latest {
                    latest = n;
                }
            }
        }
        if latest == 0 {
            return Err("no tasks in the shared store".to_string());
        }
        self.read_inner(latest, false, true, false)
    }

    /// Return the task's repository-relative path on `refs/heads/tasks`.
    pub fn relative_path(&self, task: &Task) -> String {
        let base = task.path.rsplit('/').next().unwrap_or(&task.path);
        if task.archived {
            format!("{}/{base}", archive_bucket(task.number))
        } else {
            base.to_owned()
        }
    }

    /// Create a batched history resolver anchored at `head`.
    pub fn task_history(&self, head: gix::ObjectId) -> TaskHistory<'_> {
        TaskHistory::new(self, head)
    }

    /// Resolve last-modified UTC commit timestamp (seconds) for a task on `refs/heads/tasks`.
    pub fn task_updated_unix(&self, task: &Task) -> Result<i64, String> {
        self.task_history(self.head_id)
            .last_update(task.number)
            .map(|u| u.unix_secs)
    }
}

pub(super) fn metadata_parents(root: &Path, directory: &str, kind: &str) -> Result<bool, String> {
    if directory.is_empty() {
        return Ok(true);
    }
    let mut path = root.to_path_buf();
    for part in directory.split('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(format!(
                        "{kind} directory is obstructed: {}",
                        path.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("inspect {}: {e}", path.display())),
        }
    }
    Ok(true)
}
