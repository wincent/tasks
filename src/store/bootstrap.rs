use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use gix::bstr::ByteSlice;
use gix::objs::TreeRefIter;
use gix::objs::tree::EntryKind;

use crate::discovery::{DiscoveryEnv, OpenHooks, OpenedRepository, open_fail_closed};
use crate::inspect::{read_head, reference_exact};
use crate::safe_fs::{
    SafeFsError, open_regular_append, open_regular_file, read_bounded_regular_file,
};
use crate::state::{StateLock, atomic_write, repo_state_dir, validate_existing_state_dir};
use crate::transactions::{RefTransaction, SignatureEnv, TreeEdit, branch_signatures, edit_tree};
use crate::worktrees::{
    add_attached_worktree, list_worktrees, primary_worktree_path, read_symbolic_head_branch,
};

use super::commit::create_tasks_commit;
use super::{
    BRANCH, CONFIG_SETUP, DEFAULT_TARGET_BRANCH, LOCAL_HISTORY_SETUP, RepoConfig, TaskStore,
    format_repo_config, metadata_lock_path, parse_repo_config, valid_prefix, valid_topic,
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

    pub(super) fn ensure_checkout_locked(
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
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_SYSTEM")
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
        let mut mktree = Command::new("git")
            .current_dir(&repo_dir)
            .args(["mktree"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_SYSTEM")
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
