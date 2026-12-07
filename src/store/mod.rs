pub mod history;
pub mod task;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gix::attrs;
use gix::bstr::ByteSlice;
use gix::filter::plumbing as gix_filter;
use gix::index::entry::Flags as IndexFlags;
use gix::objs::tree::EntryKind;
use gix::objs::{Commit, TreeRefIter};
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{
    ConfigRecord, DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed,
    prospective_worktree_config,
};
use crate::history::{
    TOPIC_BLOB_INVALID_UTF8, TOPIC_BLOB_TOPIC_HEADER, TreeEntry, history_paths_unsorted,
    scan_topic_blobs, tree_ticket_entries,
};
use crate::inspect::{
    STATUS_CONFLICTED, STATUS_INDEX_DELETED, STATUS_WT_DELETED, peel_commit, read_head,
    reference_exact, references_with_prefix, require_idle, resolve_commit, status_and_index_audit,
    tree_at, tree_at_optional,
};
use crate::safe_fs::{
    FileIdentity, MAX_CONFIG_BYTES, SafeFsError, create_private_temp_dir, open_regular_append,
    open_regular_file, read_bounded_regular_file, remove_worktree_entry,
    validate_worktree_rel_path, write_worktree_file,
};
use crate::signing::{parse_signing_policy, sign_payload};
use crate::state::{StateLock, atomic_write, repo_state_dir, validate_existing_state_dir};
use crate::transactions::{
    RefTransaction, SignatureEnv, TreeEdit, branch_signatures, commit_buffer, edit_tree,
    evaluate_branch_config, validate_index_format_file, write_signed_commit,
};
use crate::worktrees::{
    ActorSignature, add_attached_worktree, configured_external_filters, list_worktrees,
    primary_worktree_path, read_symbolic_head_branch, safe_filter_options_from_records,
};

pub use history::*;
pub use task::*;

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
    pub head_id: gix::ObjectId,
    pub tickets: Vec<PlannedArchiveTicket>,
}

/// Path to the shared metadata lock file (`<common_dir>/tasks/lock`),
/// matching Go `internal/store/session.go`.
pub fn metadata_lock_path(common_dir: &Path) -> PathBuf {
    repo_state_dir(common_dir).join("lock")
}

struct UpsertItem<'a> {
    path: &'a str,
    bytes: &'a [u8],
    mode: u32,
    blob_id: Option<gix::ObjectId>,
    create_only: bool,
}

struct RenameCheck<'a> {
    number: usize,
    source: &'a str,
    destination: &'a str,
}

struct CommitSpec<'a> {
    upserts: Vec<UpsertItem<'a>>,
    deletes: Vec<&'a str>,
    message: &'a str,
    require_exact_head: bool,
    bootstrap_checkout: bool,
    rename: Option<RenameCheck<'a>>,
    moves: Vec<(usize, String, String, bool)>,
}

fn parse_ticket_topic_path(name: &str) -> Option<String> {
    let base = name.rsplit('/').next().unwrap_or(name);
    let (prefix, number, _) = parse_ticket_base(base)?;
    if !in_ticket_location(name, number) {
        return None;
    }
    Some(format_id(&prefix, number))
}

/// Validate that a destination branch name is not in the reserved `task/`
/// namespace (case-insensitively), matching Go `destination.validate`.
pub fn validate_destination_name(topic: &str) -> Result<(), String> {
    if topic.to_ascii_lowercase().starts_with("task/") {
        return Err(format!(
            "topic {topic:?} is in the reserved task/ branch namespace"
        ));
    }
    Ok(())
}

/// Resolve the destination branch for `task`, validating both `default_target`
/// and any `Topic:` header against the reserved `task/` namespace.
pub fn resolve_task_destination(task: &Task, default_target: &str) -> Result<String, String> {
    validate_destination_name(default_target)?;
    let dest = match parse_topic(&task.content)? {
        Some(topic) => topic,
        None => default_target.to_owned(),
    };
    validate_destination_name(&dest).map_err(|e| format!("{}: {e}", task.id()))?;
    Ok(dest)
}

/// Metadata store anchored at `refs/heads/tasks` and its optional linked worktree
/// at `<parent(common_dir)>/tasks`.
pub struct TaskStore<'a> {
    pub opened: &'a OpenedRepository,
    pub env: &'a DiscoveryEnv,
    pub config: RepoConfig,
    /// Path where the `tasks` worktree lives (or would live if checked out).
    pub worktree_path: PathBuf,
    /// `true` if `worktree_path` is checked out and backed by `refs/heads/tasks`.
    pub checked_out: bool,
    pub head_id: gix::ObjectId,
}

impl<'a> TaskStore<'a> {
    /// Expected linked worktree directory for the `tasks` branch.
    pub fn location(opened: &OpenedRepository) -> PathBuf {
        let parent = opened
            .common_dir
            .parent()
            .unwrap_or(opened.common_dir.as_path());
        parent.join("tasks")
    }

    /// Load repository configuration from committed `.tasks.yml` on `refs/heads/tasks`,
    /// verifying that the branch exists and is a direct branch (matching Go `store.LoadConfig`).
    pub fn load_config(opened: &OpenedRepository) -> Result<RepoConfig, String> {
        Self::load_config_with_head(opened).map(|(config, _)| config)
    }

    fn load_config_with_head(
        opened: &OpenedRepository,
    ) -> Result<(RepoConfig, gix::ObjectId), String> {
        let tasks_ref =
            reference_exact(opened, BRANCH).map_err(|_| LOCAL_HISTORY_SETUP.to_string())?;
        let head_id = tasks_ref.id.ok_or_else(|| {
            format!("{BRANCH} must be a direct branch for task configuration; {CONFIG_SETUP}")
        })?;

        let config = read_config_at(opened, head_id)?
            .ok_or_else(|| format!(".tasks.yml is missing from {BRANCH}; {CONFIG_SETUP}"))?;
        Ok((config, head_id))
    }

    /// Open an existing `tasks` store from `refs/heads/tasks` (never creates a
    /// worktree on read-only commands!). Validates any existing `tasks/`
    /// checkout or prospective worktree registrations matching Go `store.Inspect`.
    pub fn open(opened: &'a OpenedRepository, env: &'a DiscoveryEnv) -> Result<Self, String> {
        let (config, mut head_id) = Self::load_config_with_head(opened)?;

        let worktree_path = Self::location(opened);
        let worktrees = list_worktrees(opened)?;
        let checked_out = match fs::symlink_metadata(&worktree_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(format!(
                        "task checkout must be a real directory at {}; preserve obstructions and run `tasks init`",
                        worktree_path.display()
                    ));
                }
                let expected_canon =
                    fs::canonicalize(&worktree_path).unwrap_or_else(|_| worktree_path.clone());
                let registered = worktrees.iter().any(|wt| {
                    wt.invalid_reason.is_none()
                        && fs::canonicalize(&wt.path).unwrap_or_else(|_| wt.path.clone())
                            == expected_canon
                });
                if !registered {
                    return Err(format!(
                        "expected a registered tasks worktree at {}; restore its tasks branch without resetting it",
                        worktree_path.display()
                    ));
                }
                let wt = open_fail_closed(&worktree_path, env, &OpenHooks::default())?;
                let wt_common = fs::canonicalize(&wt.common_dir).unwrap_or(wt.common_dir.clone());
                let orig_common =
                    fs::canonicalize(&opened.common_dir).unwrap_or(opened.common_dir.clone());
                if wt_common != orig_common {
                    return Err(format!(
                        "task checkout belongs to another repository: {}",
                        worktree_path.display()
                    ));
                }
                let wt_head = read_head(&wt)?;
                let Some(wt_head_id) = wt_head.id else {
                    return Err(format!(
                        "{} must have the committed tasks branch checked out; preserve its edits before switching branches",
                        worktree_path.display()
                    ));
                };
                if wt_head.branch.as_deref() != Some(BRANCH) {
                    return Err(format!(
                        "{} must have the committed tasks branch checked out; preserve its edits before switching branches",
                        worktree_path.display()
                    ));
                }
                head_id = wt_head_id;
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(primary_wd) = primary_worktree_path(opened) {
                    let primary_branch = read_symbolic_head_branch(&opened.common_dir)?;
                    if primary_branch.as_deref() == Some(BRANCH) {
                        return Err(format!(
                            "tasks is checked out at {}; relocate it to {} without resetting it",
                            primary_wd.display(),
                            worktree_path.display()
                        ));
                    }
                }
                let mut invalid_wt: Option<&crate::worktrees::WorktreeInfo> = None;
                for wt in &worktrees {
                    if wt.invalid_reason.is_some() {
                        invalid_wt = Some(wt);
                        break;
                    }
                    let wt_open = open_fail_closed(&wt.path, env, &OpenHooks::default())?;
                    let wt_head = read_head(&wt_open)?;
                    if wt_head.branch.as_deref() == Some(BRANCH) {
                        return Err(format!(
                            "tasks is checked out at {}; relocate it to {} without resetting it",
                            wt.path.display(),
                            worktree_path.display()
                        ));
                    }
                }
                if let Some(wt) = invalid_wt {
                    return Err(format!(
                        "inspect invalid worktree {} before bootstrapping tasks: {}",
                        wt.path.display(),
                        wt.invalid_reason.as_deref().unwrap_or("")
                    ));
                }
                false
            }
            Err(e) => {
                return Err(format!(
                    "inspect tasks checkout {}: {e}",
                    worktree_path.display()
                ));
            }
        };

        // Enforce orphan history independence against default_target_branch (if it exists).
        let target_ref = format!("refs/heads/{}", config.default_target_branch);
        if let Ok(target) = reference_exact(opened, &target_ref) {
            let Some(target_id) = target.id else {
                return Err(format!(
                    "{} must be a direct branch to verify task history independence",
                    config.default_target_branch
                ));
            };
            verify_history_independence(opened, head_id, target_id)?;
        }

        Ok(Self {
            opened,
            env,
            config,
            worktree_path,
            checked_out,
            head_id,
        })
    }

    /// Ensure an existing local `refs/heads/tasks` branch is checked out at
    /// `<parent(common_dir)>/tasks`, even when `.tasks.yml` has not yet been
    /// committed (matching `docs/usage/getting-started.md`).
    pub fn ensure_checkout(
        opened: &OpenedRepository,
        env: &DiscoveryEnv,
    ) -> Result<PathBuf, String> {
        let lock_path = metadata_lock_path(&opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;
        Self::ensure_checkout_locked(opened, env)
    }

    fn ensure_checkout_locked(
        opened: &OpenedRepository,
        env: &DiscoveryEnv,
    ) -> Result<PathBuf, String> {
        let tasks_ref =
            reference_exact(opened, BRANCH).map_err(|_| LOCAL_HISTORY_SETUP.to_string())?;
        let head_id = tasks_ref
            .id
            .ok_or_else(|| format!("{BRANCH} must be a direct branch"))?;

        let target_branch = match read_config_at(opened, head_id)? {
            Some(cfg) => cfg.default_target_branch,
            None => DEFAULT_TARGET_BRANCH.to_owned(),
        };

        let target_ref = format!("refs/heads/{target_branch}");
        if let Ok(target) = reference_exact(opened, &target_ref) {
            let Some(target_id) = target.id else {
                return Err(format!(
                    "{target_branch} must be a direct branch to verify task history independence"
                ));
            };
            verify_history_independence(opened, head_id, target_id)?;
        }

        let worktree_path = Self::location(opened);
        let worktrees = list_worktrees(opened)?;
        match fs::symlink_metadata(&worktree_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(format!(
                        "task checkout must be a real directory at {}; preserve obstructions and run `tasks init`",
                        worktree_path.display()
                    ));
                }
                let expected_canon =
                    fs::canonicalize(&worktree_path).unwrap_or_else(|_| worktree_path.clone());
                let registered = worktrees.iter().any(|wt| {
                    wt.invalid_reason.is_none()
                        && fs::canonicalize(&wt.path).unwrap_or_else(|_| wt.path.clone())
                            == expected_canon
                });
                if !registered {
                    return Err(format!(
                        "expected a registered tasks worktree at {}; restore its tasks branch without resetting it",
                        worktree_path.display()
                    ));
                }
                let wt = open_fail_closed(&worktree_path, env, &OpenHooks::default())?;
                let wt_common = fs::canonicalize(&wt.common_dir).unwrap_or(wt.common_dir.clone());
                let orig_common =
                    fs::canonicalize(&opened.common_dir).unwrap_or(opened.common_dir.clone());
                if wt_common != orig_common {
                    return Err(format!(
                        "task checkout belongs to another repository: {}",
                        worktree_path.display()
                    ));
                }
                let wt_head = read_head(&wt)?;
                if wt_head.branch.as_deref() != Some(BRANCH) || wt_head.id.is_none() {
                    return Err(format!(
                        "{} must have the committed tasks branch checked out; preserve its edits before switching branches",
                        worktree_path.display()
                    ));
                }
                ensure_tasks_excluded(&opened.common_dir)?;
                Ok(worktree_path)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(primary_wd) = primary_worktree_path(opened) {
                    let primary_branch = read_symbolic_head_branch(&opened.common_dir)?;
                    if primary_branch.as_deref() == Some(BRANCH) {
                        return Err(format!(
                            "tasks is checked out at {}; relocate it to {} without resetting it",
                            primary_wd.display(),
                            worktree_path.display()
                        ));
                    }
                }
                for wt in &worktrees {
                    if let Some(ref reason) = wt.invalid_reason {
                        return Err(format!(
                            "inspect invalid worktree {} before bootstrapping tasks: {reason}",
                            wt.path.display()
                        ));
                    }
                    let wt_open = open_fail_closed(&wt.path, env, &OpenHooks::default())?;
                    let wt_head = read_head(&wt_open)?;
                    if wt_head.branch.as_deref() == Some(BRANCH) {
                        return Err(format!(
                            "tasks is checked out at {}; relocate it to {} without resetting it",
                            wt.path.display(),
                            worktree_path.display()
                        ));
                    }
                }
                ensure_tasks_excluded(&opened.common_dir)?;
                add_attached_worktree(opened, env, "tasks", &worktree_path, BRANCH)?;
                Ok(worktree_path)
            }
            Err(e) => Err(format!(
                "inspect tasks checkout {}: {e}",
                worktree_path.display()
            )),
        }
    }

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

    fn archive_entries(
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

    /// Initialize orphan `refs/heads/tasks` branch with `.tasks.yml` (CAS create,
    /// optional commit signing, and linked worktree checkout).
    pub fn init(
        opened: &'a OpenedRepository,
        env: &'a DiscoveryEnv,
        prefix: &str,
        default_target_branch: Option<&str>,
        sig_env: &SignatureEnv,
        checkout_worktree: bool,
    ) -> Result<Self, String> {
        let upper = prefix.to_ascii_uppercase();
        if !valid_prefix(&upper) {
            return Err(format!(
                "invalid prefix {prefix:?}: must start with an uppercase ASCII letter followed by uppercase letters or digits"
            ));
        }
        let target_branch = default_target_branch.unwrap_or(DEFAULT_TARGET_BRANCH);
        if !valid_topic(target_branch) || target_branch.to_ascii_lowercase().starts_with("task/") {
            return Err(format!("invalid default_target_branch {target_branch:?}"));
        }

        let lock_path = metadata_lock_path(&opened.common_dir);
        let _lock = StateLock::try_exclusive(&lock_path).map_err(|e| e.to_string())?;

        if reference_exact(opened, BRANCH).is_ok() {
            return Err("tasks branch already exists".to_string());
        }

        let cfg = RepoConfig {
            prefix: upper,
            default_target_branch: target_branch.to_owned(),
        };
        let cfg_text = format_repo_config(&cfg);
        let cfg_blob = opened
            .repo
            .write_blob(cfg_text.as_bytes())
            .map_err(|e| format!("write .tasks.yml blob: {e}"))?
            .detach();
        let tree_id = edit_tree(
            opened,
            None,
            &[TreeEdit {
                path: ".tasks.yml".to_string(),
                entry: Some((cfg_blob, 0o100644)),
            }],
        )?;

        let sigs = branch_signatures(opened, env, BRANCH, sig_env)?;
        let commit_id = create_tasks_commit(
            opened,
            env,
            tree_id,
            &[],
            &sigs.author,
            &sigs.committer,
            "chore: initialize tasks branch\n",
        )?;

        let mut expected = BTreeMap::new();
        expected.insert(BRANCH.to_string(), None);
        let tx = RefTransaction::prepare(
            opened,
            Some(BRANCH),
            Some(commit_id),
            &expected,
            Some(sigs.committer),
            "initialize tasks",
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;

        let worktree_path = Self::location(opened);
        let mut checked_out = false;
        if checkout_worktree && !worktree_path.exists() {
            ensure_tasks_excluded(&opened.common_dir)?;
            add_attached_worktree(opened, env, "tasks", &worktree_path, BRANCH)?;
            checked_out = true;
        }

        Ok(Self {
            opened,
            env,
            config: cfg,
            worktree_path,
            checked_out,
            head_id: commit_id,
        })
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

    /// Re-read the current committed `refs/heads/tasks` head revision, verifying
    /// that a checked-out `tasks/` worktree is still on `refs/heads/tasks`.
    pub fn current_head_id(&self) -> Result<gix::ObjectId, String> {
        if self.checked_out {
            let wt = open_fail_closed(&self.worktree_path, self.env, &OpenHooks::default())
                .map_err(|e| {
                    format!("open tasks worktree {}: {e}", self.worktree_path.display())
                })?;
            let wt_head = read_head(&wt)?;
            if wt_head.branch.as_deref() != Some(BRANCH) {
                return Err("task checkout is not on the committed tasks branch".to_string());
            }
            wt_head
                .id
                .ok_or_else(|| "task checkout is not on the committed tasks branch".to_string())
        } else {
            let r =
                reference_exact(self.opened, BRANCH).map_err(|e| format!("read {BRANCH}: {e}"))?;
            r.id.ok_or_else(|| "task checkout is not on the committed tasks branch".to_string())
        }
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

    /// Allocate the next strictly monotonically increasing task number by
    /// scanning legacy `ledger.json`, untracked/staged files in `tasks/`, and
    /// all historical paths reachable from `refs/heads/tasks` and
    /// `refs/remotes/*/tasks` (across prefix changes) so retired numbers are
    /// never reused.
    pub fn next_task_number(&self) -> Result<usize, String> {
        self.next_task_number_at(self.head_id)
    }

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

    /// Check whether an artifact filename collides with an existing committed
    /// artifact for `task` (including case-insensitive filesystem aliases in a
    /// checked-out `tasks/` worktree, matching Go `Store.ArtifactPresent`).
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

    /// Fast ODB scan of all committed `Topic:` values across active + archived
    /// tickets at `self.head_id`, failing closed on invalid archive bucket
    /// directories, non-regular ticket entries, invalid UTF-8, or malformed topics.
    pub fn committed_topics(&self) -> Result<HashMap<String, String>, String> {
        self.committed_topics_at(self.head_id)
    }

    /// Fast ODB scan of all committed `Topic:` values across active + archived
    /// tickets (including legacy prefixes) at `revision`.
    pub fn committed_topics_at(
        &self,
        revision: gix::ObjectId,
    ) -> Result<HashMap<String, String>, String> {
        let mut all_entries = self.entries("", Some(revision))?;
        let (archived, arch_failures) = self.archive_entries(Some(revision));
        if !arch_failures.is_empty() {
            return Err(arch_failures.join("\n"));
        }
        all_entries.extend(archived);

        let mut candidates: Vec<(String, String, gix::ObjectId)> = Vec::new();
        let mut non_regular_name: Option<String> = None;
        for entry in all_entries {
            let Some(id) = parse_ticket_topic_path(&entry.name) else {
                continue;
            };
            let Some(ref tree) = entry.tree else {
                continue;
            };
            if tree.mode != 0o100644 && tree.mode != 0o100755 {
                non_regular_name = Some(entry.name);
                break;
            }
            candidates.push((entry.name, id, tree.id));
        }

        let oids: Vec<gix::ObjectId> = candidates.iter().map(|c| c.2).collect();
        let mut topics: HashMap<String, String> = HashMap::new();
        if !oids.is_empty() {
            let scan = scan_topic_blobs(self.opened, &oids);
            for m in scan.matches {
                let (ref name, ref id, _) = candidates[m.index];
                if m.flags & TOPIC_BLOB_INVALID_UTF8 != 0 {
                    return Err(format!("read topic in {name}: task must be UTF-8"));
                }
                let text = std::str::from_utf8(&m.data)
                    .map_err(|_| format!("read topic in {name}: task must be UTF-8"))?;
                let topic = if m.flags == TOPIC_BLOB_TOPIC_HEADER {
                    parse_topic_header(text)
                } else {
                    parse_topic(text)
                }
                .map_err(|e| format!("read topic in {name}: {e}"))?;
                if let Some(t) = topic {
                    match topics.get(&t) {
                        Some(existing) if existing.as_str() <= id.as_str() => {}
                        _ => {
                            topics.insert(t, id.clone());
                        }
                    }
                }
            }
            if let Some(err) = scan.failed_err {
                if let Some(idx) = scan.failed_index {
                    if let Some((name, _, _)) = candidates.get(idx) {
                        return Err(format!("read topic in {name}: {err}"));
                    }
                }
                return Err(err);
            }
        }
        if let Some(name) = non_regular_name {
            return Err(format!("read topic in {name}: task must be a regular file"));
        }
        Ok(topics)
    }

    /// Read recorded `Topic:` values from dirty, untracked, ignored, or
    /// index-flagged ticket files in the checked-out `tasks/` working tree
    /// without re-reading clean committed tickets (matching Go `Store.WorkingTopics`).
    pub fn working_topics(&self) -> Result<HashMap<String, String>, String> {
        if !self.checked_out {
            return Ok(HashMap::new());
        }
        let rd = fs::read_dir(&self.worktree_path)
            .map_err(|e| format!("read tasks worktree {}: {e}", self.worktree_path.display()))?;
        let mut scope_paths: Vec<String> = Vec::new();
        for item in rd {
            let item = item.map_err(|e| {
                format!("read tasks worktree {}: {e}", self.worktree_path.display())
            })?;
            let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name == ARCHIVE_DIR || parse_ticket_topic_path(&name).is_some() {
                scope_paths.push(name);
            }
        }

        let wt = open_fail_closed(&self.worktree_path, self.env, &OpenHooks::default())
            .map_err(|e| format!("open tasks worktree {}: {e}", self.worktree_path.display()))?;
        let scope_refs: Vec<&str> = scope_paths.iter().map(String::as_str).collect();
        let (changes, _) = status_and_index_audit(&wt, true, Some(&scope_refs))?;

        validate_index_format_file(&wt.repo.index_path(), wt.repo.object_hash())?;
        let index = wt
            .repo
            .open_index()
            .map_err(|e| format!("open tasks index: {e}"))?;

        struct WorkingCandidate {
            id: String,
            allow_missing: bool,
        }
        let mut candidates: BTreeMap<String, WorkingCandidate> = BTreeMap::new();
        for change in changes {
            let Some(id) = parse_ticket_topic_path(&change.path) else {
                continue;
            };
            let allow_missing = (change.status
                & (STATUS_WT_DELETED | STATUS_INDEX_DELETED | STATUS_CONFLICTED))
                != 0;
            candidates
                .entry(change.path)
                .and_modify(|c| c.allow_missing = c.allow_missing || allow_missing)
                .or_insert(WorkingCandidate { id, allow_missing });
        }
        for entry in index.entries() {
            let flagged = entry.flags.intersects(
                IndexFlags::ASSUME_VALID | IndexFlags::SKIP_WORKTREE | IndexFlags::INTENT_TO_ADD,
            ) || entry.stage() != gix::index::entry::Stage::Unconflicted;
            if !flagged {
                continue;
            }
            let path = entry.path(&index).to_str_lossy().into_owned();
            let Some(id) = parse_ticket_topic_path(&path) else {
                continue;
            };
            let allow_missing = entry
                .flags
                .intersects(IndexFlags::SKIP_WORKTREE | IndexFlags::ASSUME_VALID)
                || entry.stage() != gix::index::entry::Stage::Unconflicted;
            candidates
                .entry(path)
                .and_modify(|c| c.allow_missing = c.allow_missing || allow_missing)
                .or_insert(WorkingCandidate { id, allow_missing });
        }

        if candidates.is_empty() {
            return Ok(HashMap::new());
        }

        let mut topics: HashMap<String, String> = HashMap::new();
        let mut checked_dirs: HashSet<String> = HashSet::new();
        for (name, candidate) in candidates {
            if let Some((dir, _)) = name.rsplit_once('/') {
                if !dir.is_empty() && checked_dirs.insert(dir.to_owned()) {
                    metadata_parents(&self.worktree_path, dir, ARCHIVE_DIR)?;
                }
            }
            let full = self.worktree_path.join(&name);
            let mut file = match open_regular_file(&full, true) {
                Ok((f, _)) => f,
                Err(SafeFsError::NotFound) => {
                    if candidate.allow_missing {
                        continue;
                    }
                    return Err(format!(
                        "read topic in {name}: task disappeared while reading"
                    ));
                }
                Err(SafeFsError::NotRegularFile) => {
                    return Err(format!("read topic in {name}: task must be a regular file"));
                }
                Err(SafeFsError::TooLarge(limit)) => {
                    return Err(format!(
                        "read topic in {name}: file exceeds maximum size of {limit} bytes"
                    ));
                }
                Err(SafeFsError::Io(e)) => {
                    return Err(format!("read topic in {name}: {e}"));
                }
            };
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|e| format!("read topic in {name}: {e}"))?;
            let text = std::str::from_utf8(&buf)
                .map_err(|_| format!("read topic in {name}: task must be UTF-8"))?;
            let topic = parse_topic(text).map_err(|e| format!("read topic in {name}: {e}"))?;
            if let Some(t) = topic {
                match topics.get(&t) {
                    Some(existing) if existing.as_str() <= candidate.id.as_str() => {}
                    _ => {
                        topics.insert(t, candidate.id);
                    }
                }
            }
        }
        Ok(topics)
    }

    /// Check both committed and working-tree recorded `Topic:` values so local
    /// edits cannot hide a destination already recorded in shared history and
    /// uncommitted local tickets also protect their target branch.
    pub fn recorded_topics(&self) -> Result<HashMap<String, String>, String> {
        let mut topics = self.committed_topics_at(self.head_id)?;
        for (topic, id) in self.working_topics()? {
            match topics.get(&topic) {
                Some(existing) if existing.as_str() <= id.as_str() => {}
                _ => {
                    topics.insert(topic, id);
                }
            }
        }
        Ok(topics)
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
        let actual = resolve_task_destination(&task, &self.config.default_target_branch)?;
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
            let actual = resolve_task_destination(&task, &self.config.default_target_branch)?;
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

    fn commit_spec_locked(
        &mut self,
        mut spec: CommitSpec<'_>,
        sig_env: &SignatureEnv,
    ) -> Result<gix::ObjectId, String> {
        // 1. Validate all literal paths before touching anything.
        for u in &spec.upserts {
            validate_worktree_rel_path(u.path.as_bytes())?;
        }
        for &del in &spec.deletes {
            validate_worktree_rel_path(del.as_bytes())?;
        }

        // 2. Re-read fresh head under the metadata lock.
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
                let prev_entry = lookup_entry_in_tree(self.opened, old_tree, rel)?;
                let cur_entry = lookup_entry_in_tree(self.opened, cur_tree, rel)?;
                if prev_entry != cur_entry {
                    return Err(format!(
                        "refs/heads/tasks modified {rel:?} concurrently; retry"
                    ));
                }
            }
            self.head_id = cur_head;
        }

        let base_tree = self
            .opened
            .repo
            .find_commit(cur_head)
            .map_err(|e| format!("read tasks head: {e}"))?
            .tree_id()
            .map_err(|e| format!("read tasks tree: {e}"))?
            .detach();

        // 3. Populate preserved committed blob OID + mode for archive/unarchive moves.
        if !spec.moves.is_empty() {
            for (idx, (_, src, dst, _)) in spec.moves.iter().enumerate() {
                if lookup_entry_in_tree(self.opened, base_tree, dst)?.is_some() {
                    return Err(format!(
                        "archive move destination path already committed: {dst}"
                    ));
                }
                let Some((src_mode, src_oid)) = lookup_entry_in_tree(self.opened, base_tree, src)?
                else {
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

        // 4. Preflight committed tree parent obstructions and create_only collisions.
        for u in &spec.upserts {
            preflight_tree_parents(self.opened, base_tree, u.path)?;
            if u.create_only && lookup_entry_in_tree(self.opened, base_tree, u.path)?.is_some() {
                return Err(format!("path already committed: {}", u.path));
            }
        }
        if let Some(ref ren) = spec.rename {
            if lookup_entry_in_tree(self.opened, base_tree, ren.destination)?.is_some() {
                return Err(format!(
                    "destination path already committed: {}",
                    ren.destination
                ));
            }
        }

        // 5. If prospective, validate prospective filter attributes BEFORE bootstrapping
        //    `tasks/` (so a filter refusal never materializes `tasks/`).
        if !self.checked_out {
            let prospective_records =
                prospective_worktree_config(self.opened, self.env, "tasks", Some(BRANCH))?;
            let prospective_index = self
                .opened
                .repo
                .index_from_tree(&base_tree)
                .map_err(|e| format!("read prospective tasks tree index: {e}"))?;
            let _ = validate_mutation_filters(
                &self.opened.repo,
                &prospective_records,
                &prospective_index,
                AttrSource::IdMapping,
                &spec.upserts,
                &spec.deletes,
                &spec.moves,
            )?;
            if spec.bootstrap_checkout {
                Self::ensure_checkout_locked(self.opened, self.env)?;
                self.checked_out = true;
            }
        }

        // 6. Preflight checked-out `tasks/` worktree (filters, cleanliness, index
        //    obstructions, parent symlinks, APFS rename collisions, move duplicates).
        let mut rename_alias: Option<FileIdentity> = None;
        let (wt_opened, cleaned_blobs) = if self.checked_out {
            let wt = open_fail_closed(&self.worktree_path, self.env, &OpenHooks::default())
                .map_err(|e| {
                    format!("open tasks worktree {}: {e}", self.worktree_path.display())
                })?;
            let wt_head = read_head(&wt)?;
            if wt_head.branch.as_deref() != Some(BRANCH) {
                return Err(format!(
                    "tasks worktree {} is not checked out to {BRANCH}",
                    self.worktree_path.display()
                ));
            }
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

            // Preflight parent directories on disk (symlink_metadata) + index obstructions
            // BEFORE status scan and BEFORE committing `refs/heads/tasks`.
            for u in &spec.upserts {
                preflight_worktree_parents(&self.worktree_path, u.path)?;
                if let Some(obs) = find_index_obstruction(&index, u.path, u.create_only) {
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
                check_index_ticket_duplicates(&index, &self.config.prefix, ren.number, ren.source)?;
                if let Some(obs) = find_index_obstruction(&index, ren.destination, true) {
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
                        let parent_dir = dst_full.parent().unwrap_or(self.worktree_path.as_path());
                        let src_base = ren.source.rsplit('/').next().unwrap_or(ren.source);
                        let dst_base = ren
                            .destination
                            .rsplit('/')
                            .next()
                            .unwrap_or(ren.destination);
                        let mut found_src = false;
                        let rd = fs::read_dir(parent_dir)
                            .map_err(|e| format!("read directory {}: {e}", parent_dir.display()))?;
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
            for &(number, ref src, _, archive) in &spec.moves {
                let fresh = self.read(number)?;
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
                check_index_ticket_duplicates(&index, &self.config.prefix, number, src)?;
            }

            let selected: Vec<&str> = spec
                .upserts
                .iter()
                .map(|u| u.path)
                .chain(spec.deletes.iter().copied())
                .collect();
            let (changes, audit) = status_and_index_audit(&wt, false, Some(&selected))?;
            if audit.has_conflicts || !changes.is_empty() {
                return Err(format!(
                    "tasks worktree {} has uncommitted changes on selected paths; commit or clean them first",
                    self.worktree_path.display()
                ));
            }
            (Some(wt), cleaned)
        } else {
            let prospective_records =
                prospective_worktree_config(self.opened, self.env, "tasks", Some(BRANCH))?;
            let prospective_index = self
                .opened
                .repo
                .index_from_tree(&base_tree)
                .map_err(|e| format!("read prospective tasks tree index: {e}"))?;
            let cleaned = validate_mutation_filters(
                &self.opened.repo,
                &prospective_records,
                &prospective_index,
                AttrSource::IdMapping,
                &spec.upserts,
                &spec.deletes,
                &spec.moves,
            )?;
            (None, cleaned)
        };

        // 7. Build tree edits (writing blobs only after all preflight checks pass).
        let mut edits = Vec::with_capacity(spec.upserts.len() + spec.deletes.len());
        for &del in &spec.deletes {
            edits.push(TreeEdit {
                path: del.to_owned(),
                entry: None,
            });
        }
        for (u, cleaned) in spec.upserts.iter().zip(cleaned_blobs.iter()) {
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
                new_tree,
                &spec.upserts,
                &spec.deletes,
                spec.rename.as_ref().zip(rename_alias),
            )?;
        }
        Ok(commit_id)
    }

    fn sync_checked_out_worktree_spec(
        &self,
        wt_opened: &OpenedRepository,
        new_tree: gix::ObjectId,
        upserts: &[UpsertItem<'_>],
        deletes: &[&str],
        alias_rename: Option<(&RenameCheck<'_>, FileIdentity)>,
    ) -> Result<(), String> {
        validate_index_format_file(&wt_opened.repo.index_path(), wt_opened.repo.object_hash())?;
        if let Some((ren, expected_src_id)) = alias_rename {
            let u = &upserts[0];
            install_alias_rename(
                &self.worktree_path,
                ren.source,
                ren.destination,
                u.bytes,
                u.mode,
                expected_src_id,
            )?;
        } else {
            for &del in deletes {
                let _ = remove_worktree_entry(&self.worktree_path, del.as_bytes())?;
            }
            for u in upserts {
                let perm = if u.mode == 0o100755 {
                    Some(0o755)
                } else {
                    None
                };
                if u.create_only {
                    write_worktree_file(
                        &self.worktree_path,
                        u.path.as_bytes(),
                        u.bytes,
                        false,
                        perm,
                    )?;
                } else {
                    ensure_worktree_parent_dirs(&self.worktree_path, u.path)?;
                    let full = self.worktree_path.join(u.path);
                    atomic_write(&full, u.bytes)?;
                    if let Some(mode) = perm {
                        fs::set_permissions(&full, fs::Permissions::from_mode(mode))
                            .map_err(|e| format!("chmod {}: {e}", u.path))?;
                    }
                }
            }
        }
        let target_index = wt_opened
            .repo
            .index_from_tree(&new_tree)
            .map_err(|e| format!("read updated tasks tree: {e}"))?;
        let mut current = wt_opened
            .repo
            .open_index()
            .map_err(|e| format!("open tasks index: {e}"))?;
        let touched: HashSet<&[u8]> = upserts
            .iter()
            .map(|u| u.path.as_bytes())
            .chain(deletes.iter().map(|p| p.as_bytes()))
            .collect();
        current.remove_entries(|_, path, _| touched.contains(&path.as_bytes()));
        for u in upserts {
            if let Some(entry) = target_index.entry_by_path(u.path.into()) {
                current.dangerously_push_entry(
                    gix::index::entry::Stat::default(),
                    entry.id,
                    gix::index::entry::Flags::empty(),
                    entry.mode,
                    u.path.into(),
                );
            }
        }
        current.sort_entries();
        current
            .write(Default::default(), Default::default())
            .map_err(|e| format!("write tasks index: {e}"))?;
        Ok(())
    }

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
        let mut tickets = Vec::with_capacity(selected.len());
        for task in selected {
            let rel = self.relative_path(task);
            let Some(entry) = lookup_entry_in_tree(self.opened, head_tree, &rel)? else {
                return Err(format!(
                    "{}: cannot preview an uncommitted or missing archive source",
                    task.id()
                ));
            };
            let current = self.read(task.number)?;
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
        Ok(ArchivePlan {
            head_id: self.head_id,
            tickets,
        })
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

        let cur_head = reference_exact(self.opened, BRANCH)?
            .id
            .ok_or_else(|| "refs/heads/tasks is symbolic".to_string())?;
        self.head_id = cur_head;
        let cur_tree = self
            .opened
            .repo
            .find_commit(cur_head)
            .map_err(|e| format!("read tasks head: {e}"))?
            .tree_id()
            .map_err(|e| format!("read tasks tree: {e}"))?
            .detach();

        let mut selected = Vec::with_capacity(plan.tickets.len());
        let mut need_history = Vec::new();
        for planned in &plan.tickets {
            let current = self.read(planned.task.number)?;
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
            let entry = lookup_entry_in_tree(self.opened, cur_tree, &rel)?;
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
        self.move_selected_locked(selected, true, &msg, sig_env)
    }

    /// Archive or unarchive one or more task numbers in a single atomic commit.
    pub fn move_tasks(
        &mut self,
        numbers: &[usize],
        archive: bool,
        sig_env: &SignatureEnv,
    ) -> Result<Vec<Task>, String> {
        if numbers.is_empty() {
            return Ok(Vec::new());
        }
        let lock_path = metadata_lock_path(&self.opened.common_dir);
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;

        let cur_head = reference_exact(self.opened, BRANCH)?
            .id
            .ok_or_else(|| "refs/heads/tasks is symbolic".to_string())?;
        self.head_id = cur_head;

        let mut selected = Vec::with_capacity(numbers.len());
        for &n in numbers {
            let t = self.read(n)?;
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
        self.move_selected_locked(selected, archive, &msg, sig_env)
    }

    fn move_selected_locked(
        &mut self,
        selected: Vec<Task>,
        archive: bool,
        message: &str,
        sig_env: &SignatureEnv,
    ) -> Result<Vec<Task>, String> {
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
        self.commit_spec_locked(
            CommitSpec {
                upserts: upsert_items,
                deletes: del_refs,
                message,
                require_exact_head: true,
                bootstrap_checkout: true,
                rename: None,
                moves,
            },
            sig_env,
        )?;
        Ok(moved)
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

        // Enforce exact head + re-verify unarchived task existence under the metadata lock
        // so a concurrent archive or deletion cannot be bypassed by storing artifacts.
        let cur_head = reference_exact(self.opened, BRANCH)?
            .id
            .ok_or_else(|| "refs/heads/tasks is symbolic".to_string())?;
        if cur_head != self.head_id {
            return Err("tasks ref differs from caller expectation".to_string());
        }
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
        for rel in &stored_paths {
            preflight_tree_parents(self.opened, base_tree, rel)?;
        }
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
        if !self.checked_out {
            let prospective_records =
                prospective_worktree_config(self.opened, self.env, "tasks", Some(BRANCH))?;
            let prospective_index = self
                .opened
                .repo
                .index_from_tree(&base_tree)
                .map_err(|e| format!("read prospective tasks tree index: {e}"))?;
            let _ = validate_mutation_filters(
                &self.opened.repo,
                &prospective_records,
                &prospective_index,
                AttrSource::IdMapping,
                &upsert_items,
                &[],
                &[],
            )?;
            Self::ensure_checkout_locked(self.opened, self.env)?;
            self.checked_out = true;
        }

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
            let wt = open_fail_closed(&self.worktree_path, self.env, &OpenHooks::default())
                .map_err(|e| {
                    format!("open tasks worktree {}: {e}", self.worktree_path.display())
                })?;
            let probe_anchor = deepest_existing_real_dir(&self.worktree_path, &dir);
            let probe_parent = match (
                fs::symlink_metadata(&probe_anchor),
                fs::symlink_metadata(&wt.git_dir),
            ) {
                (Ok(a), Ok(g))
                    if FileIdentity::from_metadata(&a).dev
                        == FileIdentity::from_metadata(&g).dev =>
                {
                    wt.git_dir.as_path()
                }
                _ => probe_anchor.as_path(),
            };
            check_intra_batch_filesystem_aliases(probe_parent, files, &task.id())?;
        }

        let msg = format!("chore: store artifacts for {}", task.id());
        self.commit_spec_locked(
            CommitSpec {
                upserts: upsert_items,
                deletes: Vec::new(),
                message: &msg,
                require_exact_head: true,
                bootstrap_checkout: false,
                rename: None,
                moves: Vec::new(),
            },
            sig_env,
        )?;
        Ok(stored_paths)
    }
}

fn preflight_tree_parents(
    opened: &OpenedRepository,
    base_tree: gix::ObjectId,
    rel: &str,
) -> Result<(), String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() <= 1 {
        return Ok(());
    }
    let mut prefix = String::new();
    for &part in &parts[..parts.len() - 1] {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        if let Some((mode, _)) = lookup_entry_in_tree(opened, base_tree, &prefix)? {
            if mode != 0o040000 {
                return Err(format!("directory is obstructed in tasks: {prefix}"));
            }
        }
    }
    Ok(())
}

fn preflight_worktree_parents(root: &Path, rel: &str) -> Result<(), String> {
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

fn ensure_worktree_parent_dirs(root: &Path, rel: &str) -> Result<(), String> {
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
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur)
                    .map_err(|e| format!("create task worktree dir {}: {e}", cur.display()))?;
            }
            Err(e) => return Err(format!("inspect {}: {e}", cur.display())),
        }
    }
    Ok(())
}

fn find_index_obstruction(
    index: &gix::index::State,
    rel: &str,
    reject_exact: bool,
) -> Option<String> {
    let mut ancestors: Vec<String> = Vec::new();
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() > 1 {
        let mut prefix = String::new();
        for &part in &parts[..parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            ancestors.push(prefix.clone());
        }
    }
    let child_prefix = format!("{rel}/");
    for entry in index.entries() {
        let p = entry.path(index).to_str_lossy();
        if reject_exact && p == rel {
            return Some(p.into_owned());
        }
        if p.starts_with(&child_prefix) {
            return Some(p.into_owned());
        }
        if ancestors.iter().any(|a| a == p.as_ref()) {
            return Some(p.into_owned());
        }
    }
    None
}

fn check_index_ticket_duplicates(
    index: &gix::index::State,
    prefix: &str,
    number: usize,
    expected_source: &str,
) -> Result<(), String> {
    for entry in index.entries() {
        let p = entry.path(index).to_str_lossy();
        let base = p.rsplit('/').next().unwrap_or(&p);
        if let Some((pref, n, _)) = parse_ticket_base(base) {
            if pref == prefix
                && n == number
                && in_ticket_location(&p, n)
                && p.as_ref() != expected_source
            {
                return Err(format!(
                    "ambiguous {}: duplicate path in the task index: {p}",
                    format_id(prefix, number)
                ));
            }
        }
    }
    Ok(())
}

fn validate_mutation_filters(
    repo: &gix::Repository,
    records: &[ConfigRecord],
    index: &gix::index::State,
    attr_source: AttrSource,
    upserts: &[UpsertItem<'_>],
    deletes: &[&str],
    moves: &[(usize, String, String, bool)],
) -> Result<Vec<Vec<u8>>, String> {
    let ext_filters = configured_external_filters(records);
    let filter_opts = safe_filter_options_from_records(records)?;
    let mut attr_stack = repo
        .attributes_only(index, attr_source)
        .map_err(|e| format!("load attributes: {e}"))?
        .detach();
    let mut attr_outcome = attr_stack.selected_attribute_matches([
        "filter",
        "working-tree-encoding",
        "text",
        "eol",
        "ident",
    ]);
    let mut pipeline =
        gix_filter::Pipeline::new(Default::default(), repo.object_hash(), filter_opts);
    let objects = &repo.objects;

    let check_filter = |attr_stack: &mut gix::worktree::Stack,
                        attr_outcome: &mut attrs::search::Outcome,
                        rel: &str|
     -> Result<(), String> {
        let platform = attr_stack
            .at_entry(
                rel.as_bytes().as_bstr(),
                Some(EntryKind::Blob.into()),
                objects,
            )
            .map_err(|e| format!("read attributes for '{rel}': {e}"))?;
        platform.matching_attributes(attr_outcome);
        if let Some(m) = attr_outcome.iter_selected().next() {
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
        Ok(())
    };

    for &del in deletes {
        check_filter(&mut attr_stack, &mut attr_outcome, del)?;
    }

    let mut cleaned_all = Vec::with_capacity(upserts.len());
    for u in upserts {
        check_filter(&mut attr_stack, &mut attr_outcome, u.path)?;
        let cleaned =
            clean_bytes_for_path(&mut pipeline, &mut attr_stack, objects, u.path, u.bytes)?;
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
                let cleaned_src =
                    clean_bytes_for_path(&mut pipeline, &mut attr_stack, objects, src, u.bytes)?;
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
    objects: &gix::OdbHandle,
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

fn install_alias_rename(
    root: &Path,
    source: &str,
    destination: &str,
    content: &[u8],
    mode: u32,
    expected_src_id: FileIdentity,
) -> Result<(), String> {
    let src_full = root.join(source);
    let dst_full = root.join(destination);
    let parent_dir = dst_full.parent().unwrap_or(root);
    let dst_base = destination.rsplit('/').next().unwrap_or(destination);

    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    // 1. Write new contents to a unique temporary file in parent_dir and fsync.
    let mut temp_path = None;
    for attempt in 0u64..64 {
        let candidate = parent_dir.join(format!(".task-rename-{pid}-{nanos}-{attempt}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut f) => {
                if let Err(e) = f.write_all(content).and_then(|()| f.sync_all()) {
                    drop(f);
                    let _ = fs::remove_file(&candidate);
                    return Err(format!("write rename temp {}: {e}", candidate.display()));
                }
                if mode == 0o100755 {
                    let _ = f.set_permissions(fs::Permissions::from_mode(0o755));
                }
                temp_path = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create rename temp: {e}")),
        }
    }
    let temp_path = temp_path
        .ok_or_else(|| "create rename temp: failed to allocate unique filename".to_string())?;

    // 2. Link a durable backup of source before vacating the aliased slot.
    let mut backup_path = None;
    for attempt in 0u64..64 {
        let candidate = parent_dir.join(format!(".task-backup-{pid}-{nanos}-{attempt}"));
        match fs::hard_link(&src_full, &candidate) {
            Ok(()) => {
                backup_path = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                let _ = fs::remove_file(&temp_path);
                return Err(format!("create rename backup link: {e}"));
            }
        }
    }
    let backup_path = match backup_path {
        Some(p) => p,
        None => {
            let _ = fs::remove_file(&temp_path);
            return Err("could not reserve backup name for task rename".to_string());
        }
    };

    // 3. Verify source inode, vacate source, install destination with exact casing.
    let cur_src = fs::symlink_metadata(&src_full).map_err(|e| {
        let _ = fs::remove_file(&temp_path);
        let _ = fs::remove_file(&backup_path);
        format!("inspect rename source {source}: {e}")
    })?;
    if FileIdentity::from_metadata(&cur_src) != expected_src_id {
        let _ = fs::remove_file(&temp_path);
        let _ = fs::remove_file(&backup_path);
        return Err(format!("task rename source changed: {source}"));
    }
    if let Err(e) = fs::remove_file(&src_full) {
        let _ = fs::remove_file(&temp_path);
        let _ = fs::remove_file(&backup_path);
        return Err(format!("remove rename source {source}: {e}"));
    }
    if let Err(e) = fs::hard_link(&temp_path, &dst_full) {
        let _ = fs::hard_link(&backup_path, &src_full);
        let _ = fs::remove_file(&temp_path);
        let _ = fs::remove_file(&backup_path);
        return Err(format!("install rename destination {destination}: {e}"));
    }
    let _ = fs::remove_file(&temp_path);

    // 4. Verify literal destination casing on disk.
    match literal_dir_entry_exists(parent_dir, dst_base) {
        Ok(true) => {
            let _ = fs::remove_file(&backup_path);
            Ok(())
        }
        Ok(false) => {
            let _ = fs::remove_file(&dst_full);
            let _ = fs::hard_link(&backup_path, &src_full);
            let _ = fs::remove_file(&backup_path);
            Err(format!(
                "filesystem did not preserve renamed filename case: {destination}"
            ))
        }
        Err(e) => {
            let _ = fs::remove_file(&backup_path);
            Err(e)
        }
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

fn create_tasks_commit(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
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
        let dir = opened.work_dir.as_deref().unwrap_or(&opened.common_dir);
        let sig = sign_payload(&policy, &payload, committer, dir, env.home.as_deref())?;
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

fn read_config_at(
    opened: &OpenedRepository,
    commit_id: gix::ObjectId,
) -> Result<Option<RepoConfig>, String> {
    let tree_id = opened
        .repo
        .find_commit(commit_id)
        .map_err(|e| format!("read .tasks.yml on {BRANCH}: {e}"))?
        .tree_id()
        .map_err(|e| format!("read .tasks.yml on {BRANCH}: {e}"))?
        .detach();
    let hash_kind = opened.repo.object_hash();
    let obj = opened
        .repo
        .find_object(tree_id)
        .map_err(|e| format!("read .tasks.yml on {BRANCH}: {e}"))?;
    for e in TreeRefIter::from_bytes(&obj.data, hash_kind) {
        let e = e.map_err(|err| format!("read .tasks.yml on {BRANCH}: {err}"))?;
        if e.filename == b".tasks.yml".as_bstr() {
            if !matches!(e.mode.kind(), EntryKind::Blob | EntryKind::BlobExecutable) {
                return Err(format!(
                    ".tasks.yml on {BRANCH} must be a regular file; {CONFIG_SETUP}"
                ));
            }
            let blob = opened
                .repo
                .find_blob(e.oid.to_owned())
                .map_err(|err| format!("read .tasks.yml on {BRANCH}: {err}"))?;
            return parse_repo_config(&blob.detach().data).map(Some);
        }
    }
    Ok(None)
}

fn metadata_parents(root: &Path, directory: &str, kind: &str) -> Result<bool, String> {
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

fn lookup_entry_in_tree(
    opened: &OpenedRepository,
    mut tree_id: gix::ObjectId,
    rel_path: &str,
) -> Result<Option<(u32, gix::ObjectId)>, String> {
    let hash_kind = opened.repo.object_hash();
    let parts: Vec<&str> = rel_path.split('/').collect();
    for (idx, &part) in parts.iter().enumerate() {
        let is_last = idx + 1 == parts.len();
        let obj = opened
            .repo
            .find_object(tree_id)
            .map_err(|e| format!("read tree {tree_id}: {e}"))?;
        let mut found = None;
        for e in TreeRefIter::from_bytes(&obj.data, hash_kind) {
            let e = e.map_err(|err| format!("parse tree: {err}"))?;
            if e.filename == part.as_bytes().as_bstr() {
                if is_last {
                    return Ok(Some((e.mode.value() as u32, e.oid.to_owned())));
                } else if e.mode.is_tree() {
                    found = Some(e.oid.to_owned());
                    break;
                } else {
                    return Ok(None);
                }
            }
        }
        match found {
            Some(next) => tree_id = next,
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// Verify `refs/heads/tasks` shares no commit ancestry with `target_id`
/// (with best-effort persisted witness cache under `<common_dir>/tasks/history-independence`).
pub fn verify_history_independence(
    opened: &OpenedRepository,
    tasks_id: gix::ObjectId,
    target_id: gix::ObjectId,
) -> Result<(), String> {
    if tasks_id == target_id {
        return Err(
            "refs/heads/tasks must be an orphan branch independent of implementation history"
                .to_string(),
        );
    }
    let witness_path = repo_state_dir(&opened.common_dir).join("history-independence");
    let needle = format!("{tasks_id} {target_id}");
    let existing_witness = read_bounded_regular_file(&witness_path, true, 16 << 10)
        .ok()
        .and_then(|(bytes, _)| String::from_utf8(bytes).ok());
    if let Some(ref text) = existing_witness {
        if text.lines().any(|l| l == needle) {
            return Ok(());
        }
    }
    match opened.repo.merge_base(tasks_id, target_id) {
        Ok(Some(_)) => {
            return Err(
                "refs/heads/tasks shares commit history with the target branch; keep tasks as an orphan branch"
                    .to_string(),
            );
        }
        Ok(None) => {}
        Err(e) => {
            return Err(format!(
                "cannot verify refs/heads/tasks history independence: {e}"
            ));
        }
    }
    // Best-effort witness persistence when state dir exists as a real directory.
    if witness_path
        .parent()
        .is_some_and(|dir| validate_existing_state_dir(dir).unwrap_or(false))
    {
        let existing = existing_witness.as_deref().unwrap_or("v1\n");
        let mut lines: Vec<&str> = existing
            .lines()
            .filter(|l| *l != "v1" && !l.is_empty())
            .collect();
        if !lines.contains(&needle.as_str()) {
            lines.push(&needle);
            if lines.len() > 64 {
                lines.drain(..lines.len() - 64);
            }
            let mut out = String::from("v1\n");
            for l in lines {
                out.push_str(l);
                out.push('\n');
            }
            let _ = atomic_write(&witness_path, out.as_bytes());
        }
    }
    Ok(())
}

/// Add `/tasks/` to `<common_dir>/info/exclude` when the tasks worktree sits
/// inside the primary worktree, matching `bootstrap.go:ignoreCheckoutAt`.
/// Validates `.git/info` via `symlink_metadata`, reads `exclude` via
/// `O_NOFOLLOW | O_NONBLOCK` + regular-file check (propagating non-NotFound
/// errors), matches exact `line == "/tasks/"` (stripping at most trailing `\r`),
/// and appends via `O_CREAT | O_WRONLY | O_APPEND | O_NOFOLLOW | O_NONBLOCK`
/// + `fstat` regular check + `sync_all` to preserve existing mode and inode.
pub fn ensure_tasks_excluded(common_dir: &std::path::Path) -> Result<(), String> {
    let info_dir = common_dir.join("info");
    if let Err(e) = fs::create_dir(&info_dir) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("create info dir: {e}"));
        }
    }
    let info_meta =
        fs::symlink_metadata(&info_dir).map_err(|e| format!("inspect info dir: {e}"))?;
    if info_meta.file_type().is_symlink() || !info_meta.file_type().is_dir() {
        return Err("Git info directory must be a real directory".to_string());
    }

    let exclude = info_dir.join("exclude");
    let data = match open_regular_file(&exclude, true) {
        Ok((mut file, _)) => {
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|e| format!("read Git exclude {}: {e}", exclude.display()))?;
            buf
        }
        Err(SafeFsError::NotFound) => Vec::new(),
        Err(SafeFsError::NotRegularFile) => {
            return Err(format!(
                "Git exclude must be a regular file: {}",
                exclude.display()
            ));
        }
        Err(SafeFsError::TooLarge(limit)) => {
            return Err(format!(
                "read Git exclude {}: file exceeds maximum size of {limit} bytes",
                exclude.display()
            ));
        }
        Err(SafeFsError::Io(e)) => {
            return Err(format!("read Git exclude {}: {e}", exclude.display()));
        }
    };

    for line in data.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line == b"/tasks/" {
            return Ok(());
        }
    }

    let suffix = if !data.is_empty() && !data.ends_with(b"\n") {
        "\n/tasks/\n"
    } else {
        "/tasks/\n"
    };
    let mut file = open_regular_append(&exclude, 0o644).map_err(|e| match e {
        SafeFsError::NotRegularFile => {
            format!("Git exclude must be a regular file: {}", exclude.display())
        }
        other => format!("open Git exclude {}: {other}", exclude.display()),
    })?;
    file.write_all(suffix.as_bytes())
        .map_err(|e| format!("write Git exclude {}: {e}", exclude.display()))?;
    file.sync_all()
        .map_err(|e| format!("sync Git exclude {}: {e}", exclude.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    fn run_git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).expect("utf8 stdout")
    }

    #[test]
    fn open_reports_go_guidance_for_missing_and_symlink_tasks_yml() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);

        // Empty orphan refs/heads/tasks without .tasks.yml
        let empty_tree = run_git(&repo_dir, &["hash-object", "-t", "tree", "/dev/null"]);
        let empty_commit = run_git(
            &repo_dir,
            &["commit-tree", empty_tree.trim(), "-m", "empty tasks"],
        );
        run_git(&repo_dir, &["update-ref", BRANCH, empty_commit.trim(), ""]);

        let env = DiscoveryEnv {
            home: Some(tmp.path().to_path_buf()),
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let err = TaskStore::open(&opened, &env).err().unwrap();
        assert_eq!(
            err,
            format!(".tasks.yml is missing from {BRANCH}; {CONFIG_SETUP}")
        );

        // Symlink .tasks.yml on refs/heads/tasks
        let blob = run_git(&repo_dir, &["hash-object", "-w", "--stdin"]);
        let mut mktree = Command::new("git")
            .current_dir(&repo_dir)
            .args(["mktree"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        writeln!(
            mktree.stdin.as_mut().unwrap(),
            "120000 blob {}\t.tasks.yml",
            blob.trim()
        )
        .unwrap();
        let mktree_out = mktree.wait_with_output().unwrap();
        assert!(mktree_out.status.success());
        let symlink_tree = String::from_utf8(mktree_out.stdout).unwrap();
        let symlink_commit = run_git(
            &repo_dir,
            &[
                "commit-tree",
                symlink_tree.trim(),
                "-p",
                empty_commit.trim(),
                "-m",
                "symlink config",
            ],
        );
        run_git(
            &repo_dir,
            &[
                "update-ref",
                BRANCH,
                symlink_commit.trim(),
                empty_commit.trim(),
            ],
        );

        let opened2 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let err = TaskStore::open(&opened2, &env).err().unwrap();
        assert_eq!(
            err,
            format!(".tasks.yml on {BRANCH} must be a regular file; {CONFIG_SETUP}")
        );
    }
}
