use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gix::bstr::ByteSlice;
use gix::objs::TreeRefIter;
use gix::objs::tree::EntryKind;

use crate::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use crate::inspect::{read_head, reference_exact, try_reference_exact};
use crate::safe_fs::{
    MAX_CONFIG_BYTES, SafeFsError, open_regular_append_at, read_bounded_regular_file,
    read_bounded_regular_file_at,
};
use crate::state::{StateLock, atomic_write, repo_state_dir, validate_existing_state_dir};
use crate::sys;
use crate::transactions::{RefTransaction, SignatureEnv, TreeEdit, branch_signatures, edit_tree};
use crate::worktrees::{
    add_attached_worktree, list_worktrees, primary_worktree_path, read_symbolic_head_branch,
};

use super::commit::create_tasks_commit;
use super::{
    BRANCH, CONFIG_SETUP, DEFAULT_TARGET_BRANCH, DEFAULT_TASK_BRANCH_PREFIX, LOCAL_HISTORY_SETUP,
    RepoConfig, TaskStore, format_repo_config, metadata_lock_path, parse_repo_config, valid_prefix,
    valid_topic, validate_destination_name,
};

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
    /// verifying that the branch exists and is a direct branch.
    pub(crate) fn load_config(opened: &OpenedRepository) -> Result<RepoConfig, String> {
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
    /// checkout or prospective worktree registrations.
    pub fn open(opened: &'a OpenedRepository, env: &'a DiscoveryEnv) -> Result<Self, String> {
        Self::open_with_checkout(opened, env).map(|(store, _)| store)
    }

    pub(super) fn open_with_checkout(
        opened: &'a OpenedRepository,
        env: &'a DiscoveryEnv,
    ) -> Result<(Self, Option<Box<OpenedRepository>>), String> {
        Self::open_inner(opened, env, || {})
    }

    fn open_inner(
        opened: &'a OpenedRepository,
        env: &'a DiscoveryEnv,
        before_worktree_head: impl FnOnce(),
    ) -> Result<(Self, Option<Box<OpenedRepository>>), String> {
        let (mut config, mut head_id) = Self::load_config_with_head(opened)?;
        before_worktree_head();

        let worktree_path = Self::location(opened);
        let (checked_out, validated_wt) =
            match validate_checkout_state(opened, env, &worktree_path)? {
                ValidatedCheckout::CheckedOut {
                    wt,
                    head_id: wt_head_id,
                } => {
                    if wt_head_id != head_id {
                        config = read_config_at(opened, wt_head_id)?.ok_or_else(|| {
                            format!(".tasks.yml is missing from {BRANCH}; {CONFIG_SETUP}")
                        })?;
                        head_id = wt_head_id;
                    }
                    (true, Some(wt))
                }
                ValidatedCheckout::Prospective => (false, None),
            };

        // Enforce orphan history independence against default_target_branch (if it exists).
        let target_ref = format!("refs/heads/{}", config.default_target_branch);
        if let Some(target) = try_reference_exact(opened, &target_ref)? {
            let Some(target_id) = target.id else {
                return Err(format!(
                    "{} must be a direct branch to verify task history independence",
                    config.default_target_branch
                ));
            };
            verify_history_independence(opened, head_id, target_id)?;
        }

        Ok((
            Self {
                opened,
                env,
                config,
                worktree_path,
                checked_out,
                head_id,
            },
            validated_wt,
        ))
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

    pub(super) fn ensure_checkout_locked(
        opened: &OpenedRepository,
        env: &DiscoveryEnv,
    ) -> Result<PathBuf, String> {
        let (worktree_path, _, _) = Self::ensure_checkout_locked_inner(opened, env, None)?;
        Ok(worktree_path)
    }

    pub(super) fn ensure_checkout_locked_validated(
        opened: &OpenedRepository,
        env: &DiscoveryEnv,
        expected_head: gix::ObjectId,
    ) -> Result<Box<OpenedRepository>, String> {
        let (_, wt, _) = Self::ensure_checkout_locked_inner(opened, env, Some(expected_head))?;
        Ok(wt)
    }

    fn ensure_checkout_locked_inner(
        opened: &OpenedRepository,
        env: &DiscoveryEnv,
        expected_head: Option<gix::ObjectId>,
    ) -> Result<(PathBuf, Box<OpenedRepository>, gix::ObjectId), String> {
        let tasks_ref =
            reference_exact(opened, BRANCH).map_err(|_| LOCAL_HISTORY_SETUP.to_string())?;
        let head_id = tasks_ref
            .id
            .ok_or_else(|| format!("{BRANCH} must be a direct branch"))?;
        if let Some(expected) = expected_head {
            if head_id != expected {
                return Err("tasks ref differs from caller expectation".to_string());
            }
        }

        let target_branch = match read_config_at(opened, head_id)? {
            Some(cfg) => cfg.default_target_branch,
            None => DEFAULT_TARGET_BRANCH.to_owned(),
        };

        let target_ref = format!("refs/heads/{target_branch}");
        if let Some(target) = try_reference_exact(opened, &target_ref)? {
            let Some(target_id) = target.id else {
                return Err(format!(
                    "{target_branch} must be a direct branch to verify task history independence"
                ));
            };
            verify_history_independence(opened, head_id, target_id)?;
        }

        let worktree_path = Self::location(opened);
        match validate_checkout_state(opened, env, &worktree_path)? {
            ValidatedCheckout::CheckedOut {
                wt,
                head_id: wt_head_id,
            } => {
                if let Some(expected) = expected_head {
                    if wt_head_id != expected {
                        return Err("tasks ref differs from caller expectation".to_string());
                    }
                }
                ensure_tasks_excluded(&opened.common_dir)?;
                Ok((worktree_path, wt, wt_head_id))
            }
            ValidatedCheckout::Prospective => {
                ensure_tasks_excluded(&opened.common_dir)?;
                add_attached_worktree(opened, env, "tasks", &worktree_path, BRANCH)?;
                match validate_checkout_state(opened, env, &worktree_path)? {
                    ValidatedCheckout::CheckedOut {
                        wt,
                        head_id: wt_head_id,
                    } => {
                        if let Some(expected) = expected_head {
                            if wt_head_id != expected {
                                return Err("tasks ref differs from caller expectation".to_string());
                            }
                        }
                        Ok((worktree_path, wt, wt_head_id))
                    }
                    ValidatedCheckout::Prospective => Err(format!(
                        "expected a registered tasks worktree at {}; restore its tasks branch without resetting it",
                        worktree_path.display()
                    )),
                }
            }
        }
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
        if !valid_topic(target_branch)
            || validate_destination_name(target_branch, &upper, DEFAULT_TASK_BRANCH_PREFIX).is_err()
        {
            return Err(format!("invalid default_target_branch {target_branch:?}"));
        }

        let lock_path = metadata_lock_path(&opened.common_dir);
        let _lock = StateLock::try_exclusive(&lock_path).map_err(|e| e.to_string())?;

        if reference_exact(opened, BRANCH).is_ok() {
            return Err("tasks branch already exists".to_string());
        }

        let worktree_path = Self::location(opened);
        if checkout_worktree {
            let worktrees = list_worktrees(opened)?;
            match fs::symlink_metadata(&worktree_path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        return Err(format!(
                            "task checkout must be a real directory at {}; preserve obstructions and run `tasks init`",
                            worktree_path.display()
                        ));
                    }
                    let _ =
                        open_registered_tasks_worktree(opened, env, &worktree_path, &worktrees)?;
                    return Err(format!(
                        "{} must have the committed tasks branch checked out; preserve its edits before switching branches",
                        worktree_path.display()
                    ));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    ensure_tasks_not_checked_out_elsewhere(
                        opened,
                        env,
                        &worktree_path,
                        &worktrees,
                    )?;
                    let wt_admin = opened.common_dir.join("worktrees").join("tasks");
                    match fs::symlink_metadata(&wt_admin) {
                        Ok(_) => {
                            return Err(format!(
                                "worktree registration already exists: {}",
                                wt_admin.display()
                            ));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(format!(
                                "inspect worktree registration {}: {e}",
                                wt_admin.display()
                            ));
                        }
                    }
                }
                Err(e) => {
                    return Err(format!(
                        "inspect tasks checkout {}: {e}",
                        worktree_path.display()
                    ));
                }
            }
        }

        let cfg = RepoConfig {
            prefix: upper,
            default_target_branch: target_branch.to_owned(),
            task_branch_prefix: DEFAULT_TASK_BRANCH_PREFIX.to_owned(),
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
            &opened.common_dir,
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

        let checked_out = if checkout_worktree {
            Self::ensure_checkout_locked(opened, env)?;
            true
        } else {
            false
        };

        Ok(Self {
            opened,
            env,
            config: cfg,
            worktree_path,
            checked_out,
            head_id: commit_id,
        })
    }

    /// Re-read the current committed `refs/heads/tasks` head revision, verifying
    /// that a checked-out `tasks/` worktree is still on `refs/heads/tasks`.
    pub(crate) fn current_head_id(&self) -> Result<gix::ObjectId, String> {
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
}

pub(super) enum ValidatedCheckout {
    /// `<parent(common_dir)>/tasks` is absent and `refs/heads/tasks` is not
    /// checked out in the primary worktree or any other linked worktree.
    Prospective,
    /// `<parent(common_dir)>/tasks` is a real directory registered as a linked
    /// worktree of this repository with committed `refs/heads/tasks` checked out.
    CheckedOut {
        wt: Box<OpenedRepository>,
        head_id: gix::ObjectId,
    },
}

/// Nonmutating checkout inspection matching `TaskStore::open`: validates a
/// present canonical `tasks/` worktree (real directory, registered worktree,
/// committed `refs/heads/tasks`) or verifies that `refs/heads/tasks` is not
/// checked out elsewhere when the canonical path is absent.
pub(super) fn validate_checkout_state(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    worktree_path: &Path,
) -> Result<ValidatedCheckout, String> {
    let worktrees = list_worktrees(opened)?;
    match fs::symlink_metadata(worktree_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(format!(
                    "task checkout must be a real directory at {}; preserve obstructions and run `tasks init`",
                    worktree_path.display()
                ));
            }
            let wt = open_registered_tasks_worktree(opened, env, worktree_path, &worktrees)?;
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
            Ok(ValidatedCheckout::CheckedOut {
                wt: Box::new(wt),
                head_id: wt_head_id,
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure_tasks_not_checked_out_elsewhere(opened, env, worktree_path, &worktrees)?;
            Ok(ValidatedCheckout::Prospective)
        }
        Err(e) => Err(format!(
            "inspect tasks checkout {}: {e}",
            worktree_path.display()
        )),
    }
}

fn open_registered_tasks_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    worktree_path: &Path,
    worktrees: &[crate::worktrees::WorktreeInfo],
) -> Result<OpenedRepository, String> {
    let expected_canon =
        fs::canonicalize(worktree_path).unwrap_or_else(|_| worktree_path.to_path_buf());
    let Some(registered_wt) = worktrees.iter().find(|wt| {
        wt.invalid_reason.is_none()
            && fs::canonicalize(&wt.path).unwrap_or_else(|_| wt.path.clone()) == expected_canon
    }) else {
        return Err(format!(
            "expected a registered tasks worktree at {}; restore its tasks branch without resetting it",
            worktree_path.display()
        ));
    };
    let expected_git_dir = fs::canonicalize(
        opened
            .common_dir
            .join("worktrees")
            .join(&registered_wt.name),
    )
    .map_err(|e| {
        format!(
            "inspect invalid worktree {} before bootstrapping tasks: {e}",
            worktree_path.display()
        )
    })?;
    let wt = open_fail_closed(worktree_path, env, &OpenHooks::default()).map_err(|e| {
        format!(
            "inspect invalid worktree {} before bootstrapping tasks: {e}",
            worktree_path.display()
        )
    })?;
    if wt.common_dir != opened.common_dir {
        return Err(format!(
            "task checkout belongs to another repository: {}",
            worktree_path.display()
        ));
    }
    if wt.git_dir != expected_git_dir {
        return Err(format!(
            "inspect invalid worktree {} before bootstrapping tasks: invalid .git link (expected gitdir {})",
            worktree_path.display(),
            expected_git_dir.display()
        ));
    }
    Ok(wt)
}

fn ensure_tasks_not_checked_out_elsewhere(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    worktree_path: &Path,
    worktrees: &[crate::worktrees::WorktreeInfo],
) -> Result<(), String> {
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
    for wt in worktrees {
        if let Some(ref reason) = wt.invalid_reason {
            return Err(format!(
                "inspect invalid worktree {} before bootstrapping tasks: {reason}",
                wt.path.display()
            ));
        }
        let expected_git_dir = fs::canonicalize(opened.common_dir.join("worktrees").join(&wt.name))
            .map_err(|e| {
                format!(
                    "inspect invalid worktree {} before bootstrapping tasks: {e}",
                    wt.path.display()
                )
            })?;
        let wt_open = open_fail_closed(&wt.path, env, &OpenHooks::default()).map_err(|e| {
            format!(
                "inspect invalid worktree {} before bootstrapping tasks: {e}",
                wt.path.display()
            )
        })?;
        if wt_open.common_dir != opened.common_dir || wt_open.git_dir != expected_git_dir {
            return Err(format!(
                "inspect invalid worktree {} before bootstrapping tasks: invalid .git link (expected gitdir {})",
                wt.path.display(),
                expected_git_dir.display()
            ));
        }
        let wt_head = read_head(&wt_open)?;
        if wt_head.branch.as_deref() == Some(BRANCH) {
            return Err(format!(
                "tasks is checked out at {}; relocate it to {} without resetting it",
                wt.path.display(),
                worktree_path.display()
            ));
        }
    }
    Ok(())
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
    let state_dir = repo_state_dir(&opened.common_dir);
    let state_dir_exists = validate_existing_state_dir(&state_dir)?;
    let witness_path = state_dir.join("history-independence");
    let needle = format!("{tasks_id} {target_id}");
    let existing_witness = if state_dir_exists {
        read_bounded_regular_file(&witness_path, true, 16 << 10)
            .ok()
            .and_then(|(bytes, _)| String::from_utf8(bytes).ok())
    } else {
        None
    };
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
    if state_dir_exists && validate_existing_state_dir(&state_dir)? {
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
/// inside the primary worktree.
/// Anchors `<common_dir>` and opens `<common_dir>/info` once via
/// `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, reads
/// `exclude` relative to that directory FD with bounded non-blocking regular-file
/// checks (propagating non-NotFound errors), matches exact `line == "/tasks/"`
/// (stripping at most trailing `\r`), appends via `openat`
/// (`O_CREAT | O_WRONLY | O_APPEND | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`) +
/// `fstat` regular check + `sync_all` to preserve existing mode and inode, and
/// fsyncs the `info` directory FD (plus `<common_dir>` when `info` was newly
/// created).
pub(crate) fn ensure_tasks_excluded(common_dir: &std::path::Path) -> Result<(), String> {
    let common_fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(common_dir)
        .map_err(|e| format!("open common dir {}: {e}", common_dir.display()))?;

    let info_created = match sys::mkdirat(&common_fd, c"info", 0o777) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(format!("create info dir: {e}")),
    };

    let info_fd = sys::openat_dir_nofollow(&common_fd, c"info").map_err(|e| {
        if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            "Git info directory must be a real directory".to_string()
        } else {
            format!("inspect info dir: {e}")
        }
    })?;

    let exclude = common_dir.join("info").join("exclude");
    let data = match read_bounded_regular_file_at(&info_fd, c"exclude", MAX_CONFIG_BYTES) {
        Ok((buf, _)) => buf,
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
            if info_created {
                common_fd
                    .sync_all()
                    .map_err(|e| format!("sync common dir {}: {e}", common_dir.display()))?;
            }
            return Ok(());
        }
    }

    let suffix = if !data.is_empty() && !data.ends_with(b"\n") {
        "\n/tasks/\n"
    } else {
        "/tasks/\n"
    };
    let mut file = open_regular_append_at(&info_fd, c"exclude", 0o644).map_err(|e| match e {
        SafeFsError::NotRegularFile => {
            format!("Git exclude must be a regular file: {}", exclude.display())
        }
        other => format!("open Git exclude {}: {other}", exclude.display()),
    })?;
    file.write_all(suffix.as_bytes())
        .map_err(|e| format!("write Git exclude {}: {e}", exclude.display()))?;
    file.sync_all()
        .map_err(|e| format!("sync Git exclude {}: {e}", exclude.display()))?;
    drop(file);
    fs::File::from(info_fd)
        .sync_all()
        .map_err(|e| format!("sync info dir {}: {e}", common_dir.join("info").display()))?;
    if info_created {
        common_fd
            .sync_all()
            .map_err(|e| format!("sync common dir {}: {e}", common_dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::{PermissionsGuard, skip_if_root};
    use crate::test_git::{run_git, run_git_stdin};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use tempfile::TempDir;

    fn test_env(home: &Path) -> DiscoveryEnv {
        DiscoveryEnv {
            home: Some(home.to_path_buf()),
            xdg_config_home: Some(home.join(".config")),
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        }
    }

    fn test_sig_env() -> SignatureEnv {
        SignatureEnv {
            author_name: Some("Test".to_string()),
            author_email: Some("test@example.invalid".to_string()),
            author_date: Some("1700000000 +0000".to_string()),
            committer_name: Some("Test".to_string()),
            committer_email: Some("test@example.invalid".to_string()),
            committer_date: Some("1700000000 +0000".to_string()),
            fallback_unix_secs: 1_700_000_000,
        }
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
            xdg_config_home: Some(tmp.path().join(".config")),
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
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
        let mktree_entry = format!("120000 blob {}\t.tasks.yml\n", blob.trim());
        let symlink_tree = run_git_stdin(&repo_dir, &["mktree"], mktree_entry.as_bytes());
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

    #[test]
    fn ensure_tasks_excluded_rejects_oversized_exclude_file() {
        let tmp = TempDir::new().unwrap();
        let common_dir = tmp.path().join("common");
        let info_dir = common_dir.join("info");
        fs::create_dir_all(&info_dir).unwrap();
        let exclude = info_dir.join("exclude");
        let file = fs::File::create(&exclude).unwrap();
        file.set_len(MAX_CONFIG_BYTES + 1).unwrap();

        let err = ensure_tasks_excluded(&common_dir).unwrap_err();
        assert_eq!(
            err,
            format!(
                "read Git exclude {}: file exceeds maximum size of {MAX_CONFIG_BYTES} bytes",
                exclude.display()
            )
        );
        assert_eq!(fs::metadata(&exclude).unwrap().len(), MAX_CONFIG_BYTES + 1);
    }

    #[test]
    fn ensure_tasks_excluded_rejects_symlinked_info_and_exclude_and_creates_missing_info() {
        // 1. Missing info dir is created and populated cleanly.
        {
            let tmp = TempDir::new().unwrap();
            let common_dir = tmp.path().join("common");
            fs::create_dir(&common_dir).unwrap();
            ensure_tasks_excluded(&common_dir).unwrap();
            assert_eq!(
                fs::read(common_dir.join("info").join("exclude")).unwrap(),
                b"/tasks/\n"
            );
        }

        // 2. Live symlink, dangling symlink, and regular file at `info` are all rejected.
        {
            let tmp = TempDir::new().unwrap();
            let common_dir = tmp.path().join("common");
            let outside = tmp.path().join("outside-info");
            fs::create_dir_all(&common_dir).unwrap();
            fs::create_dir_all(&outside).unwrap();

            symlink(&outside, common_dir.join("info")).unwrap();
            assert_eq!(
                ensure_tasks_excluded(&common_dir).unwrap_err(),
                "Git info directory must be a real directory"
            );
            assert!(fs::symlink_metadata(outside.join("exclude")).is_err());

            fs::remove_file(common_dir.join("info")).unwrap();
            symlink(tmp.path().join("dangling-info"), common_dir.join("info")).unwrap();
            assert_eq!(
                ensure_tasks_excluded(&common_dir).unwrap_err(),
                "Git info directory must be a real directory"
            );
            assert!(fs::symlink_metadata(tmp.path().join("dangling-info")).is_err());

            fs::remove_file(common_dir.join("info")).unwrap();
            fs::write(common_dir.join("info"), b"not-a-dir").unwrap();
            assert_eq!(
                ensure_tasks_excluded(&common_dir).unwrap_err(),
                "Git info directory must be a real directory"
            );
        }

        // 3. Live and dangling symlink at `info/exclude` are rejected without touching targets.
        {
            let tmp = TempDir::new().unwrap();
            let common_dir = tmp.path().join("common");
            let info_dir = common_dir.join("info");
            fs::create_dir_all(&info_dir).unwrap();
            let exclude = info_dir.join("exclude");

            let outside = tmp.path().join("precious.txt");
            fs::write(&outside, b"keep\n").unwrap();
            symlink(&outside, &exclude).unwrap();
            let err = ensure_tasks_excluded(&common_dir).unwrap_err();
            assert_eq!(
                err,
                format!("Git exclude must be a regular file: {}", exclude.display())
            );
            assert_eq!(fs::read(&outside).unwrap(), b"keep\n");

            fs::remove_file(&exclude).unwrap();
            let absent = tmp.path().join("absent-exclude");
            symlink(&absent, &exclude).unwrap();
            let err = ensure_tasks_excluded(&common_dir).unwrap_err();
            assert_eq!(
                err,
                format!("Git exclude must be a regular file: {}", exclude.display())
            );
            assert!(fs::symlink_metadata(&absent).is_err());
        }
    }

    #[test]
    fn ensure_tasks_excluded_rejects_unreadable_and_preserves_mode_inode_and_exact_line() {
        // Unreadable 0000 exclude file propagates error and is never clobbered.
        if !skip_if_root(
            "unreadable exclude check in ensure_tasks_excluded_rejects_unreadable_and_preserves_mode_inode_and_exact_line",
        ) {
            let tmp = TempDir::new().unwrap();
            let mut perms = PermissionsGuard::new();
            let common = tmp.path().join("common");
            fs::create_dir_all(common.join("info")).unwrap();
            let exclude = common.join("info").join("exclude");
            fs::write(&exclude, b"# secret rules\n").unwrap();
            let before_ino = fs::symlink_metadata(&exclude).unwrap().ino();
            perms.set_mode(&exclude, 0o000, 0o644);

            let res = ensure_tasks_excluded(&common);
            // Restore permissions before asserting so TempDir cleanup always succeeds.
            let after_meta = fs::symlink_metadata(&exclude).unwrap();
            perms.restore_now(&exclude);

            assert!(res.is_err(), "unreadable 0000 exclude must fail closed");
            assert_eq!(after_meta.ino(), before_ino, "inode must not be replaced");
            assert_eq!(
                fs::read(&exclude).unwrap(),
                b"# secret rules\n",
                "0000 exclude must never be clobbered"
            );
        }

        // Preserves mode (0o600) and inode, does not match leading whitespace " /tasks/" or "/tasks",
        // and matches exact "/tasks/" or "/tasks/\r".
        {
            let tmp = TempDir::new().unwrap();
            let common = tmp.path().join("common");
            fs::create_dir_all(common.join("info")).unwrap();
            let exclude = common.join("info").join("exclude");
            fs::write(&exclude, b" /tasks/\n/tasks\ntasks/").unwrap();
            fs::set_permissions(&exclude, fs::Permissions::from_mode(0o600)).unwrap();
            let before = fs::symlink_metadata(&exclude).unwrap();

            ensure_tasks_excluded(&common).unwrap();

            let after = fs::symlink_metadata(&exclude).unwrap();
            assert_eq!(after.ino(), before.ino(), "append must preserve inode");
            assert_eq!(
                after.mode() & 0o777,
                0o600,
                "append must preserve existing permissions"
            );
            assert_eq!(
                fs::read(&exclude).unwrap(),
                b" /tasks/\n/tasks\ntasks/\n/tasks/\n"
            );

            // Second call is a no-op (exact "/tasks/" matched).
            ensure_tasks_excluded(&common).unwrap();
            assert_eq!(
                fs::read(&exclude).unwrap(),
                b" /tasks/\n/tasks\ntasks/\n/tasks/\n"
            );

            // Trailing CR ("/tasks/\r\n") is also treated as exact match.
            fs::write(&exclude, b"*.log\r\n/tasks/\r\n").unwrap();
            ensure_tasks_excluded(&common).unwrap();
            assert_eq!(fs::read(&exclude).unwrap(), b"*.log\r\n/tasks/\r\n");
        }
    }

    #[test]
    fn open_reloads_config_when_worktree_head_advances_and_fails_closed_if_missing() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), b"hello\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "initial"]);

        let env = test_env(tmp.path());
        let sig_env = test_sig_env();
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let initial = TaskStore::init(&opened, &env, "OLD", Some("main"), &sig_env, true).unwrap();
        let old_id = initial.head_id.to_string();

        // 1. Advancing refs/heads/tasks with a brand-new commit created AFTER `opened`
        //    was opened (between `load_config_with_head` and `read_head(&wt)`) must
        //    reload `.tasks.yml` from `wt_head_id`.
        let reopened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let mut new_commit = String::new();
        let (store, _) = TaskStore::open_inner(&reopened, &env, || {
            let new_cfg_blob = run_git_stdin(
                &repo_dir,
                &["hash-object", "-w", "--stdin"],
                b"prefix: NEW\ndefault_target_branch: develop\n",
            );
            let new_tree_entry = format!("100644 blob {}\t.tasks.yml\n", new_cfg_blob.trim());
            let new_tree = run_git_stdin(&repo_dir, &["mktree"], new_tree_entry.as_bytes());
            new_commit = run_git(
                &repo_dir,
                &[
                    "commit-tree",
                    new_tree.trim(),
                    "-p",
                    &old_id,
                    "-m",
                    "update .tasks.yml",
                ],
            )
            .trim()
            .to_string();
            run_git(&repo_dir, &["update-ref", BRANCH, &new_commit, &old_id]);
        })
        .unwrap();
        assert!(store.checked_out);
        assert_eq!(store.head_id.to_string(), new_commit);
        assert_eq!(store.config.prefix, "NEW");
        assert_eq!(store.config.default_target_branch, "develop");

        // 2. Advancing refs/heads/tasks to a commit missing `.tasks.yml` must fail closed.
        run_git(&repo_dir, &["update-ref", BRANCH, &old_id, &new_commit]);
        let reopened2 = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let err = TaskStore::open_inner(&reopened2, &env, || {
            let empty_tree = run_git(&repo_dir, &["hash-object", "-t", "tree", "/dev/null"]);
            let missing_cfg_commit = run_git(
                &repo_dir,
                &[
                    "commit-tree",
                    empty_tree.trim(),
                    "-p",
                    &old_id,
                    "-m",
                    "remove .tasks.yml",
                ],
            );
            run_git(
                &repo_dir,
                &["update-ref", BRANCH, missing_cfg_commit.trim(), &old_id],
            );
        })
        .err()
        .unwrap();
        assert_eq!(
            err,
            format!(".tasks.yml is missing from {BRANCH}; {CONFIG_SETUP}")
        );
    }

    #[test]
    fn init_preflights_worktree_obstructions_before_creating_tasks_branch() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), b"hello\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "initial"]);

        let env = test_env(tmp.path());
        let sig_env = test_sig_env();
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let worktree_path = TaskStore::location(&opened);

        // 1. Dangling symlink at `tasks/` must fail before creating `refs/heads/tasks`.
        let absent = tmp.path().join("absent-target");
        symlink(&absent, &worktree_path).unwrap();
        let err = TaskStore::init(&opened, &env, "OBS", None, &sig_env, true)
            .err()
            .unwrap();
        assert!(
            err.contains("task checkout must be a real directory"),
            "unexpected error: {err}"
        );
        assert!(reference_exact(&opened, BRANCH).is_err());
        assert!(
            fs::symlink_metadata(&worktree_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(fs::symlink_metadata(&absent).is_err());
        fs::remove_file(&worktree_path).unwrap();

        // 2. Live symlink at `tasks/` must fail before creating `refs/heads/tasks`.
        let outside = tmp.path().join("outside-dir");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &worktree_path).unwrap();
        let err = TaskStore::init(&opened, &env, "OBS", None, &sig_env, true)
            .err()
            .unwrap();
        assert!(
            err.contains("task checkout must be a real directory"),
            "unexpected error: {err}"
        );
        assert!(reference_exact(&opened, BRANCH).is_err());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        fs::remove_file(&worktree_path).unwrap();

        // 3. Regular file at `tasks/` must fail before creating `refs/heads/tasks`.
        fs::write(&worktree_path, b"user data\n").unwrap();
        let err = TaskStore::init(&opened, &env, "OBS", None, &sig_env, true)
            .err()
            .unwrap();
        assert!(
            err.contains("task checkout must be a real directory"),
            "unexpected error: {err}"
        );
        assert!(reference_exact(&opened, BRANCH).is_err());
        assert_eq!(fs::read(&worktree_path).unwrap(), b"user data\n");
        fs::remove_file(&worktree_path).unwrap();

        // 4. Unregistered directory at `tasks/` must fail before creating `refs/heads/tasks`.
        fs::create_dir(&worktree_path).unwrap();
        fs::write(worktree_path.join("notes.txt"), b"keep\n").unwrap();
        let err = TaskStore::init(&opened, &env, "OBS", None, &sig_env, true)
            .err()
            .unwrap();
        assert!(
            err.contains("expected a registered tasks worktree"),
            "unexpected error: {err}"
        );
        assert!(reference_exact(&opened, BRANCH).is_err());
        assert_eq!(
            fs::read(worktree_path.join("notes.txt")).unwrap(),
            b"keep\n"
        );
        fs::remove_dir_all(&worktree_path).unwrap();

        // 5. Primary worktree on unborn `refs/heads/tasks` must fail before creating branch.
        run_git(&repo_dir, &["checkout", "--orphan", "tasks"]);
        let opened_orphan = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let err = TaskStore::init(&opened_orphan, &env, "OBS", None, &sig_env, true)
            .err()
            .unwrap();
        assert!(
            err.contains("tasks is checked out at"),
            "unexpected error: {err}"
        );
        assert!(reference_exact(&opened_orphan, BRANCH).is_err());
        run_git(&repo_dir, &["checkout", "-f", "main"]);

        // 6. Clean repo initializes and checks out `tasks/` cleanly.
        let opened_clean = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::init(&opened_clean, &env, "OBS", None, &sig_env, true).unwrap();
        assert!(store.checked_out);
        assert!(worktree_path.join(".tasks.yml").is_file());
        assert!(
            fs::read_to_string(opened_clean.common_dir.join("info").join("exclude"))
                .unwrap()
                .contains("/tasks/")
        );
    }

    #[test]
    fn init_rejects_preexisting_worktrees_tasks_admin_registration_before_creating_branch() {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), b"hello\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "initial"]);

        // Create a valid unrelated linked worktree whose basename is `tasks`,
        // occupying `<common_dir>/worktrees/tasks` while `<repo>/tasks` is absent.
        let unrelated_parent = tmp.path().join("other");
        fs::create_dir(&unrelated_parent).unwrap();
        let unrelated_wt = unrelated_parent.join("tasks");
        run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                "other",
                unrelated_wt.to_str().unwrap(),
                "main",
            ],
        );

        let env = test_env(tmp.path());
        let sig_env = test_sig_env();
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let worktree_path = TaskStore::location(&opened);
        let wt_admin = opened.common_dir.join("worktrees").join("tasks");
        assert!(!worktree_path.exists());
        assert!(wt_admin.is_dir());

        let err = TaskStore::init(&opened, &env, "ADM", None, &sig_env, true)
            .err()
            .unwrap();
        assert_eq!(
            err,
            format!(
                "worktree registration already exists: {}",
                wt_admin.display()
            )
        );
        assert!(
            reference_exact(&opened, BRANCH).is_err(),
            "refs/heads/tasks must not be created when worktrees/tasks admin dir already exists"
        );
        assert!(!worktree_path.exists());
        assert!(unrelated_wt.join("README.md").is_file());

        // Removing the unrelated worktree frees the registration so init succeeds.
        run_git(
            &repo_dir,
            &["worktree", "remove", unrelated_wt.to_str().unwrap()],
        );
        let opened_clean = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::init(&opened_clean, &env, "ADM", None, &sig_env, true).unwrap();
        assert!(store.checked_out);
        assert!(worktree_path.join(".tasks.yml").is_file());
    }
}
