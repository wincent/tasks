pub mod history;
pub mod task;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gix::bstr::ByteSlice;
use gix::objs::tree::EntryKind;
use gix::objs::{Commit, TreeRefIter};

use crate::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use crate::history::{
    TOPIC_BLOB_INVALID_UTF8, TOPIC_BLOB_TOPIC_HEADER, TreeEntry, history_paths_unsorted,
    scan_topic_blobs, tree_ticket_entries,
};
use crate::inspect::{
    read_head, reference_exact, require_idle, status_and_index_audit, tree_at, tree_at_optional,
};
use crate::safe_fs::{MAX_CONFIG_BYTES, SafeFsError, open_regular_file, read_bounded_regular_file};
use crate::signing::{parse_signing_policy, sign_payload};
use crate::state::{StateLock, atomic_write, repo_state_dir, validate_existing_state_dir};
use crate::transactions::{
    RefTransaction, SignatureEnv, TreeEdit, branch_signatures, commit_buffer, edit_tree,
    evaluate_branch_config, validate_index_format_file, write_signed_commit,
};
use crate::worktrees::{ActorSignature, add_attached_worktree, list_worktrees};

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

    /// Open an existing `tasks` store from `refs/heads/tasks` (never creates a
    /// worktree on read-only commands!). Validates any existing `tasks/`
    /// checkout or prospective worktree registrations matching Go `store.Inspect`.
    pub fn open(opened: &'a OpenedRepository, env: &'a DiscoveryEnv) -> Result<Self, String> {
        let tasks_ref =
            reference_exact(opened, BRANCH).map_err(|_| LOCAL_HISTORY_SETUP.to_string())?;
        let mut head_id = tasks_ref.id.ok_or_else(|| {
            format!("{BRANCH} must be a direct branch for task configuration; {CONFIG_SETUP}")
        })?;

        let config = read_config_at(opened, head_id)?
            .ok_or_else(|| format!(".tasks.yml is missing from {BRANCH}; {CONFIG_SETUP}"))?;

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
                    TaskEntry {
                        name,
                        tree: Some(entry),
                        directory,
                        invalid_utf8: false,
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
            let Some((p, digits, _)) = parse_ticket_base_raw(base) else {
                continue;
            };
            if p != self.config.prefix || parse_decimal_number(digits).ok() != Some(number) {
                continue;
            }
            let directory = entry.mode == 0o040000;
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

        let lock_path = repo_state_dir(&opened.common_dir).join("metadata.lock");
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

    fn read_inner(
        &self,
        number: usize,
        include_archived: bool,
        for_display: bool,
        strict_parse: bool,
    ) -> Result<Task, String> {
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
            return Err(format!(
                "expected one {id} task in the shared store; found 0: task not found"
            ));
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

        Ok(Task {
            number,
            title,
            status,
            path: full_path.to_string_lossy().into_owned(),
            archived: entry.name.contains('/'),
            content: text,
            activity: Vec::new(),
        })
    }

    /// Read a single ticket by number (searches active root + canonical archive bucket),
    /// enforcing strict record parsing (`parse_task_record`) and missing-committed checks.
    pub fn read(&self, number: usize) -> Result<Task, String> {
        self.read_inner(number, true, false, true)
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
            if entry.invalid_utf8 {
                continue;
            }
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
    /// scanning legacy `ledger.json` + all historical paths on `refs/heads/tasks`
    /// so deleted task numbers are never reused.
    pub fn next_task_number(&self) -> Result<usize, String> {
        let mut max_num = 0usize;
        let ledger_path = repo_state_dir(&self.opened.common_dir).join("ledger.json");
        if let Ok((bytes, _)) = read_bounded_regular_file(&ledger_path, true, MAX_CONFIG_BYTES) {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(hw) = v.get("high_water").and_then(|x| x.as_u64()) {
                    max_num = max_num.max(hw as usize);
                }
            }
        }
        // Scan entire commit history of refs/heads/tasks (depth 2 covers root + archive/<bucket>/)
        let hist_paths = history_paths_unsorted(self.opened, &[self.head_id], "", 2)?;
        for p in hist_paths {
            let base = p.rsplit('/').next().unwrap_or(&p);
            if let Some((pref, n, _)) = parse_ticket_base(base) {
                if pref == self.config.prefix && in_ticket_location(&p, n) && n > max_num {
                    max_num = n;
                }
            }
        }
        Ok(max_num + 1)
    }

    /// List committed artifact filenames under `storage/<ID>/`.
    pub fn artifacts(&self, task: &Task) -> Result<Vec<String>, String> {
        let dir = task.artifact_directory();
        match tree_at(self.opened, self.head_id, Some(&dir)) {
            Ok(entries) => {
                let mut names: Vec<String> = entries.into_iter().map(|e| e.name).collect();
                names.sort();
                Ok(names)
            }
            Err(_) => Ok(Vec::new()),
        }
    }

    /// Fast ODB scan of all committed `Topic:` values across active + archived tickets.
    pub fn committed_topics(&self) -> Result<HashMap<String, String>, String> {
        let mut candidates: Vec<(String, String, gix::ObjectId)> = Vec::new();
        for e in tree_at(self.opened, self.head_id, None)? {
            if let Some((pref, n, _)) = parse_ticket_base(&e.name) {
                if pref == self.config.prefix && (e.mode == 0o100644 || e.mode == 0o100755) {
                    candidates.push((e.name, format_id(&pref, n), e.id));
                }
            }
        }
        if let Ok(buckets) = tree_at(self.opened, self.head_id, Some(ARCHIVE_DIR)) {
            for b in buckets {
                if b.mode != 0o040000 {
                    continue;
                }
                let dir = format!("{ARCHIVE_DIR}/{}", b.name);
                if !valid_archive_bucket(&dir) {
                    continue;
                }
                for e in tree_at(self.opened, self.head_id, Some(&dir))? {
                    if let Some((pref, n, _)) = parse_ticket_base(&e.name) {
                        if pref == self.config.prefix && (e.mode == 0o100644 || e.mode == 0o100755)
                        {
                            candidates.push((
                                format!("{dir}/{}", e.name),
                                format_id(&pref, n),
                                e.id,
                            ));
                        }
                    }
                }
            }
        }
        let oids: Vec<gix::ObjectId> = candidates.iter().map(|c| c.2).collect();
        let scan = scan_topic_blobs(self.opened, &oids);
        let mut topics = HashMap::new();
        for m in scan.matches {
            let (ref name, ref id, _) = candidates[m.index];
            if m.flags & TOPIC_BLOB_INVALID_UTF8 != 0 {
                return Err(format!("read topic in {name}: task must be UTF-8"));
            }
            let text = std::str::from_utf8(&m.data)
                .map_err(|_| format!("read topic in {name}: task must be UTF-8"))?;
            let topic = if m.flags == TOPIC_BLOB_TOPIC_HEADER {
                parse_topic_header(text)?
            } else {
                parse_topic(text)?
            };
            if let Some(t) = topic {
                topics.insert(t, id.clone());
            }
        }
        if let Some(err) = scan.failed_err {
            return Err(err);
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
    /// `metadata.lock` + CAS `RefTransaction` + optional GPG/SSH commit signing,
    /// and safely mirror changes to the verified checked-out `tasks` worktree if present.
    pub fn commit_changes(
        &mut self,
        upserts: &[(&str, &[u8])],
        deletes: &[&str],
        message: &str,
        sig_env: &SignatureEnv,
    ) -> Result<gix::ObjectId, String> {
        let lock_path = repo_state_dir(&self.opened.common_dir).join("metadata.lock");
        let _lock = StateLock::acquire_with_timeout(&lock_path, Duration::from_secs(30))
            .map_err(|e| e.to_string())?;

        // Re-read fresh head under lock. If `refs/heads/tasks` moved concurrently
        // (e.g., parallel workers updating disjoint tasks), allow advancing only
        // if none of our touched paths changed between `self.head_id` and `cur_head`.
        let cur_head = reference_exact(self.opened, BRANCH)?
            .id
            .ok_or_else(|| "refs/heads/tasks is symbolic".to_string())?;
        if cur_head != self.head_id {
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
            for rel in upserts
                .iter()
                .map(|(p, _)| *p)
                .chain(deletes.iter().copied())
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

        // Preflight checked-out `tasks` worktree before mutating refs so we never
        // overwrite manual uncommitted edits in `tasks/`.
        let wt_opened = if self.checked_out {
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
            let selected: Vec<&str> = upserts
                .iter()
                .map(|(p, _)| *p)
                .chain(deletes.iter().copied())
                .collect();
            let (changes, audit) = status_and_index_audit(&wt, false, Some(&selected))?;
            if audit.has_conflicts || !changes.is_empty() {
                return Err(format!(
                    "tasks worktree {} has uncommitted changes on selected paths; commit or clean them first",
                    self.worktree_path.display()
                ));
            }
            Some(wt)
        } else {
            None
        };

        let base_tree = self
            .opened
            .repo
            .find_commit(cur_head)
            .map_err(|e| format!("read tasks head: {e}"))?
            .tree_id()
            .map_err(|e| format!("read tasks tree: {e}"))?
            .detach();

        let mut edits = Vec::with_capacity(upserts.len() + deletes.len());
        for &del in deletes {
            edits.push(TreeEdit {
                path: del.to_owned(),
                entry: None,
            });
        }
        for &(rel, bytes) in upserts {
            let blob_id = self
                .opened
                .repo
                .write_blob(bytes)
                .map_err(|e| format!("write blob for {rel}: {e}"))?
                .detach();
            edits.push(TreeEdit {
                path: rel.to_owned(),
                entry: Some((blob_id, 0o100644)),
            });
        }
        let new_tree = edit_tree(self.opened, Some(base_tree), &edits)?;
        if new_tree == base_tree {
            return Ok(cur_head);
        }

        let sigs = branch_signatures(self.opened, self.env, BRANCH, sig_env)?;
        let commit_msg = if message.ends_with('\n') {
            message.to_owned()
        } else {
            format!("{message}\n")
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
            message,
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        self.head_id = commit_id;

        // Mirror changes to the verified checked-out `tasks` worktree (updating only
        // touched entries in the index so unrelated staged/unstaged edits stay intact!).
        if let Some(wt) = wt_opened {
            self.sync_checked_out_worktree(&wt, new_tree, upserts, deletes)?;
        }
        Ok(commit_id)
    }

    fn sync_checked_out_worktree(
        &self,
        wt_opened: &OpenedRepository,
        new_tree: gix::ObjectId,
        upserts: &[(&str, &[u8])],
        deletes: &[&str],
    ) -> Result<(), String> {
        validate_index_format_file(&wt_opened.repo.index_path())?;
        for &del in deletes {
            let full = self.worktree_path.join(del);
            if fs::symlink_metadata(&full).is_ok() {
                fs::remove_file(&full).map_err(|e| format!("remove {del}: {e}"))?;
            }
        }
        for &(rel, bytes) in upserts {
            let full = self.worktree_path.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create task worktree dir {}: {e}", parent.display()))?;
            }
            atomic_write(&full, bytes)?;
        }
        let target_index = wt_opened
            .repo
            .index_from_tree(&new_tree)
            .map_err(|e| format!("read updated tasks tree: {e}"))?;
        let mut current = wt_opened
            .repo
            .open_index()
            .map_err(|e| format!("open tasks index: {e}"))?;
        let touched: std::collections::HashSet<&[u8]> = upserts
            .iter()
            .map(|(p, _)| p.as_bytes())
            .chain(deletes.iter().map(|p| p.as_bytes()))
            .collect();
        current.remove_entries(|_, path, _| touched.contains(&path.as_bytes()));
        for &(rel, _) in upserts {
            if let Some(entry) = target_index.entry_by_path(rel.into()) {
                current.dangerously_push_entry(
                    gix::index::entry::Stat::default(),
                    entry.id,
                    gix::index::entry::Flags::empty(),
                    entry.mode,
                    rel.into(),
                );
            }
        }
        current.sort_entries();
        current
            .write(Default::default(), Default::default())
            .map_err(|e| format!("write tasks index: {e}"))?;
        Ok(())
    }

    /// Archive or unarchive one or more task numbers in a single atomic commit.
    pub fn move_tasks(
        &mut self,
        numbers: &[usize],
        archive: bool,
        sig_env: &SignatureEnv,
    ) -> Result<Vec<Task>, String> {
        let mut upserts: Vec<(String, Vec<u8>)> = Vec::new();
        let mut deletes: Vec<String> = Vec::new();
        let mut moved: Vec<Task> = Vec::new();

        for &n in numbers {
            let mut t = self.read(n)?;
            if archive && t.archived {
                return Err(format!("{} is already archived", t.id()));
            }
            if !archive && !t.archived {
                return Err(format!("{} is not archived", t.id()));
            }
            let src = self.relative_path(&t);
            let base = src.rsplit('/').next().unwrap_or(&src).to_owned();
            let dst = if archive {
                format!("{}/{base}", archive_bucket(n))
            } else {
                base
            };
            deletes.push(src);
            upserts.push((dst.clone(), t.content.as_bytes().to_vec()));
            t.archived = archive;
            t.path = self.worktree_path.join(&dst).to_string_lossy().into_owned();
            moved.push(t);
        }

        let action = if archive { "archive" } else { "unarchive" };
        let ids: Vec<String> = moved.iter().map(Task::id).collect();
        let msg = format!("chore: {action} {}", ids.join(", "));
        let up_refs: Vec<(&str, &[u8])> = upserts
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        let del_refs: Vec<&str> = deletes.iter().map(String::as_str).collect();
        self.commit_changes(&up_refs, &del_refs, &msg, sig_env)?;
        Ok(moved)
    }

    /// Store one or more files as artifacts under `storage/<ID>/`.
    pub fn store_artifacts(
        &mut self,
        task: &Task,
        files: &[(String, Vec<u8>)],
        sig_env: &SignatureEnv,
    ) -> Result<Vec<String>, String> {
        let existing = self.artifacts(task)?;
        let dir = task.artifact_directory();
        let mut upserts: Vec<(String, &[u8])> = Vec::new();
        let mut stored_paths = Vec::new();
        let mut seen = std::collections::HashSet::with_capacity(files.len());

        for (name, data) in files {
            if !valid_artifact_name(name) {
                return Err(format!("invalid artifact name {name:?}"));
            }
            if !seen.insert(name.as_str()) {
                return Err(format!(
                    "duplicate artifact name {name:?} in batch for {}",
                    task.id()
                ));
            }
            if existing.iter().any(|e| e == name) {
                return Err(format!(
                    "artifact {name:?} already exists for {}",
                    task.id()
                ));
            }
            let rel = format!("{dir}/{name}");
            stored_paths.push(rel.clone());
            upserts.push((rel, data.as_slice()));
        }
        let up_refs: Vec<(&str, &[u8])> = upserts.iter().map(|(p, b)| (p.as_str(), *b)).collect();
        let msg = format!("chore: store artifacts for {}", task.id());
        self.commit_changes(&up_refs, &[], &msg, sig_env)?;
        Ok(stored_paths)
    }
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

#[allow(dead_code)]
fn _keep_safe_fs(_: SafeFsError) {}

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
    if let Ok((bytes, _)) = read_bounded_regular_file(&witness_path, true, 16 << 10) {
        if let Ok(text) = std::str::from_utf8(&bytes) {
            if text.lines().any(|l| l == needle) {
                return Ok(());
            }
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
        let existing = fs::read_to_string(&witness_path).unwrap_or_else(|_| "v1\n".to_string());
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
pub fn ensure_tasks_excluded(common_dir: &std::path::Path) -> Result<(), String> {
    let info_dir = common_dir.join("info");
    fs::create_dir_all(&info_dir).map_err(|e| format!("create info dir: {e}"))?;
    let exclude = info_dir.join("exclude");
    let existing = fs::read_to_string(&exclude).unwrap_or_default();
    if existing
        .lines()
        .any(|l| l.trim() == "/tasks/" || l.trim() == "/tasks" || l.trim() == "tasks/")
    {
        return Ok(());
    }
    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str("/tasks/\n");
    atomic_write(&exclude, next.as_bytes())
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
