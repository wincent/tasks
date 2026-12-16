use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use gix::attrs;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::filter::plumbing as gix_filter;
use gix::objs::tree::EntryKind;
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{
    ConfigRecord, ConfigScope, DiscoveryEnv, OpenedRepository, lexically_clean, parse_git_bool,
    preflight_excludes_and_attributes, prospective_worktree_config, repo_with_effective_config,
};
use crate::inspect::reference_exact;
use crate::safe_fs::{
    MAX_COMMONDIR_BYTES, MAX_HEAD_BYTES, SafeFsError, ensure_worktree_empty_dir_at,
    install_noreplace_at, read_bounded_regular_file, read_bounded_regular_file_at,
    validate_worktree_rel_path, write_worktree_file_at, write_worktree_symlink_at,
};
use crate::sys;
use crate::transactions::local_offset_minutes;

/// Linked worktree registration metadata.
/// Invalid registrations remain visible with `invalid_reason` populated and are
/// never treated as safe to delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub name: String,
    pub path: PathBuf,
    pub locked: bool,
    pub invalid_reason: Option<String>,
}

/// Explicit actor signature for reflog / commit operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorSignature {
    pub name: String,
    pub email: String,
    pub unix_seconds: i64,
    pub offset_minutes: i32,
}

impl ActorSignature {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty()
            || self.name.contains('\n')
            || self.name.contains('<')
            || self.name.contains('>')
            || self.name.contains('\0')
        {
            return Err("create signature: invalid actor name".to_string());
        }
        if self.email.trim().is_empty()
            || self.email.contains('\n')
            || self.email.contains('<')
            || self.email.contains('>')
            || self.email.contains('\0')
        {
            return Err("create signature: invalid actor email".to_string());
        }
        Ok(())
    }

    pub(crate) fn format_reflog_actor(&self) -> String {
        let sign = if self.offset_minutes < 0 { '-' } else { '+' };
        let abs = self.offset_minutes.unsigned_abs();
        let hours = abs / 60;
        let mins = abs % 60;
        format!(
            "{} <{}> {} {}{:02}{:02}",
            self.name, self.email, self.unix_seconds, sign, hours, mins
        )
    }
}

/// List all linked worktree registrations sorted by cleaned checkout path.
/// Invalid or missing-target registrations remain visible with `invalid_reason`.
pub fn list_worktrees(opened: &OpenedRepository) -> Result<Vec<WorktreeInfo>, String> {
    let worktrees_dir = opened.common_dir.join("worktrees");
    match fs::symlink_metadata(&worktrees_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "list linked worktrees: {} is not a real directory",
                worktrees_dir.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("list linked worktrees: {e}")),
    }
    let entries = match fs::read_dir(&worktrees_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("list linked worktrees: {e}")),
    };

    let mut result = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("list linked worktrees: {e}"))?;
        let wt_admin = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let locked = fs::symlink_metadata(&wt_admin).is_ok_and(|m| m.file_type().is_dir())
            && fs::symlink_metadata(wt_admin.join("locked")).is_ok();

        let (path, invalid_reason) = inspect_worktree_registration(&wt_admin);
        result.push(WorktreeInfo {
            name,
            path,
            locked,
            invalid_reason,
        });
    }
    result.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(result)
}

/// Resolve the primary (main) worktree directory for `opened`, or `None` if
/// the primary repository is bare.
pub(crate) fn primary_worktree_path(opened: &OpenedRepository) -> Option<PathBuf> {
    if opened.git_dir == opened.common_dir {
        if opened.repo.is_bare() {
            return None;
        }
        if opened.work_dir.is_some() {
            return opened.work_dir.clone();
        }
    }
    // Caller is in a linked worktree; inspect shared (non-worktree) config to
    // determine whether the primary repository is bare or has a worktree.
    let mut is_bare = false;
    let mut core_worktree: Option<String> = None;
    for rec in &opened.effective_records {
        if rec.scope == ConfigScope::Worktree {
            continue;
        }
        if rec.key == "core.bare" {
            if let Ok(b) = parse_git_bool(rec.value.as_deref()) {
                is_bare = b;
            }
        } else if rec.key == "core.worktree" {
            core_worktree = rec.value.clone();
        }
    }
    if is_bare {
        return None;
    }
    if let Some(wt) = core_worktree.filter(|s| !s.is_empty()) {
        let p = PathBuf::from(wt);
        return Some(if p.is_absolute() {
            p
        } else {
            opened.common_dir.join(p)
        });
    }
    if opened.common_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
        return opened.common_dir.parent().map(Path::to_path_buf);
    }
    None
}

/// Read `<git_dir>/HEAD` and return the symbolic branch target (e.g.
/// `Some("refs/heads/tasks")`) when HEAD is a symbolic ref, or `Ok(None)` when
/// detached or absent.
pub(crate) fn read_symbolic_head_branch(git_dir: &Path) -> Result<Option<String>, String> {
    let head_path = git_dir.join("HEAD");
    let bytes = match read_bounded_regular_file(&head_path, true, MAX_HEAD_BYTES) {
        Ok((b, _)) => b,
        Err(SafeFsError::NotFound) => return Ok(None),
        Err(e) => return Err(format!("read {}: {e}", head_path.display())),
    };
    let mut trimmed = bytes.as_slice();
    while let Some((&last, rest)) = trimmed.split_last() {
        if last == b'\r' || last == b'\n' {
            trimmed = rest;
        } else {
            break;
        }
    }
    let Some(rest) = trimmed.strip_prefix(b"ref:") else {
        return Ok(None);
    };
    let target = rest.trim_ascii();
    if target.is_empty() {
        return Ok(None);
    }
    let s = std::str::from_utf8(target)
        .map_err(|_| format!("invalid UTF-8 symbolic HEAD at {}", head_path.display()))?;
    Ok(Some(s.to_owned()))
}

/// Check whether `branch` (a fully qualified `refs/heads/...` name) is already
/// checked out in either the main worktree or any valid linked worktree.
pub(crate) fn find_branch_checkout(
    opened: &OpenedRepository,
    branch: &str,
) -> Result<Option<PathBuf>, String> {
    if let Some(primary_wd) = primary_worktree_path(opened) {
        if read_symbolic_head_branch(&opened.common_dir)?.as_deref() == Some(branch) {
            return Ok(Some(primary_wd));
        }
    }
    for wt in list_worktrees(opened)? {
        if wt.invalid_reason.is_some() {
            continue;
        }
        let wt_admin = opened.common_dir.join("worktrees").join(&wt.name);
        if read_symbolic_head_branch(&wt_admin)?.as_deref() == Some(branch) {
            return Ok(Some(wt.path));
        }
    }
    Ok(None)
}

fn inspect_worktree_registration(wt_admin: &Path) -> (PathBuf, Option<String>) {
    match fs::symlink_metadata(wt_admin) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return (
                wt_admin.to_path_buf(),
                Some("worktree admin entry is not a directory".to_string()),
            );
        }
        Err(e) => {
            return (
                wt_admin.to_path_buf(),
                Some(format!("unreadable worktree admin entry: {e}")),
            );
        }
    }

    let gitdir_file = wt_admin.join("gitdir");
    let raw_bytes = match read_bounded_regular_file(&gitdir_file, true, MAX_COMMONDIR_BYTES) {
        Ok((b, _)) => b,
        Err(e) => {
            return (
                wt_admin.to_path_buf(),
                Some(format!("unreadable gitdir file: {e}")),
            );
        }
    };
    let mut trimmed = raw_bytes.as_slice();
    while let Some((&last, rest)) = trimmed.split_last() {
        if last == b'\r' || last == b'\n' {
            trimmed = rest;
        } else {
            break;
        }
    }
    if trimmed.is_empty() {
        return (
            wt_admin.to_path_buf(),
            Some("gitdir file is empty".to_string()),
        );
    }
    if trimmed.contains(&0) {
        return (
            wt_admin.to_path_buf(),
            Some("gitdir file contains NUL byte".to_string()),
        );
    }
    if trimmed.contains(&b'\n') || trimmed.contains(&b'\r') {
        return (
            wt_admin.to_path_buf(),
            Some("gitdir file contains newline".to_string()),
        );
    }
    let raw_path = Path::new(OsStr::from_bytes(trimmed));
    let dot_git = if raw_path.is_absolute() {
        lexically_clean(raw_path)
    } else {
        lexically_clean(&wt_admin.join(raw_path))
    };
    if dot_git.file_name() != Some(OsStr::new(".git")) {
        return (
            wt_admin.to_path_buf(),
            Some("gitdir file does not reference a .git path".to_string()),
        );
    }
    let Some(checkout_path) = dot_git.parent().map(Path::to_path_buf) else {
        return (
            wt_admin.to_path_buf(),
            Some("gitdir file has no parent checkout directory".to_string()),
        );
    };

    // Validate existence of checkout directory and worktree admin metadata.
    // Missing `<checkout>/.git` intentionally flows into `open_fail_closed`
    // so broken linked worktrees fail closed.
    if !checkout_path.exists() {
        return (
            checkout_path,
            Some("worktree checkout directory is missing".to_string()),
        );
    }
    match fs::symlink_metadata(wt_admin.join("HEAD")) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return (
                checkout_path,
                Some("worktree HEAD is not a regular file".to_string()),
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (checkout_path, Some("worktree HEAD is missing".to_string()));
        }
        Err(e) => {
            return (
                checkout_path,
                Some(format!("unreadable worktree HEAD: {e}")),
            );
        }
    }
    match fs::symlink_metadata(wt_admin.join("commondir")) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return (
                checkout_path,
                Some("worktree commondir is not a regular file".to_string()),
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                checkout_path,
                Some("worktree commondir is missing".to_string()),
            );
        }
        Err(e) => {
            return (
                checkout_path,
                Some(format!("unreadable worktree commondir: {e}")),
            );
        }
    }
    (checkout_path, None)
}

/// Extract configured external filter commands (`filter.<name>.{clean,smudge,process}`)
/// from a frozen config record slice.
pub(crate) fn configured_external_filters(
    records: &[ConfigRecord],
) -> HashMap<String, HashSet<String>> {
    let mut map: HashMap<String, HashSet<String>> = HashMap::new();
    for rec in records {
        let Some(rest) = rec.key.strip_prefix("filter.") else {
            continue;
        };
        let Some(dot) = rest.rfind('.') else {
            continue;
        };
        let driver = &rest[..dot];
        let op = &rest[dot + 1..];
        if !matches!(op, "clean" | "smudge" | "process") {
            continue;
        }
        let non_empty = rec.value.as_deref().is_some_and(|v| !v.trim().is_empty());
        if non_empty {
            map.entry(driver.to_owned())
                .or_default()
                .insert(op.to_owned());
        } else if let Some(ops) = map.get_mut(driver) {
            ops.remove(op);
        }
    }
    map.retain(|_, ops| !ops.is_empty());
    map
}

/// Which side of Git's external filter pipeline is being preflighted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExternalFilterDirection {
    Clean,
    Smudge,
}

impl ExternalFilterDirection {
    fn forbidden_ops(self) -> [&'static str; 2] {
        match self {
            Self::Clean => ["clean", "process"],
            Self::Smudge => ["smudge", "process"],
        }
    }
}

/// Inspect a populated attribute outcome for a `filter=<driver>` assignment
/// whose configured driver defines any forbidden external filter operation for
/// `direction`, returning the matched driver name.
pub(crate) fn matched_external_filter(
    attr_out: &attrs::search::Outcome,
    external_filters: &HashMap<String, HashSet<String>>,
    direction: ExternalFilterDirection,
) -> Option<String> {
    let filter_match = attr_out
        .iter_selected()
        .find(|m| m.assignment.name.as_str() == "filter")?;
    let attrs::StateRef::Value(val) = filter_match.assignment.state else {
        return None;
    };
    let driver = val.as_bstr().to_str_lossy();
    let ops = external_filters.get(driver.as_ref())?;
    direction
        .forbidden_ops()
        .iter()
        .any(|&op| ops.contains(op))
        .then(|| driver.into_owned())
}

/// Format the standard ADR-0008 error refusing an external Git filter driver.
pub(crate) fn external_filter_error(path: impl std::fmt::Display, driver: &str) -> String {
    format!(
        "path '{path}' requires external filter '{driver}'; tasks does not execute external filters"
    )
}

/// Build `gix_filter::pipeline::Options` strictly from frozen `ConfigRecord`s,
/// NEVER attaching external filter drivers (so no subprocess can ever be spawned).
pub(crate) fn safe_filter_options_from_records(
    records: &[ConfigRecord],
) -> Result<gix_filter::pipeline::Options, String> {
    let mut autocrlf = gix_filter::eol::AutoCrlf::Disabled;
    let mut eol = None;
    let mut safecrlf = gix_filter::pipeline::CrlfRoundTripCheck::Skip;

    for rec in records {
        match rec.key.as_str() {
            "core.autocrlf" => {
                autocrlf = match rec
                    .value
                    .as_deref()
                    .map(|v| v.to_ascii_lowercase())
                    .as_deref()
                {
                    Some("true" | "yes" | "on" | "1") | None => gix_filter::eol::AutoCrlf::Enabled,
                    Some("input") => gix_filter::eol::AutoCrlf::Input,
                    Some("false" | "no" | "off" | "0" | "") => gix_filter::eol::AutoCrlf::Disabled,
                    _ => return Err("invalid core.autocrlf configuration".to_string()),
                };
            }
            "core.eol" => {
                eol = match rec
                    .value
                    .as_deref()
                    .map(|v| v.to_ascii_lowercase())
                    .as_deref()
                {
                    Some("lf") => Some(gix_filter::eol::Mode::Lf),
                    Some("crlf") => Some(gix_filter::eol::Mode::CrLf),
                    Some("native") | Some("") => None,
                    _ => return Err("invalid core.eol configuration".to_string()),
                };
            }
            "core.safecrlf" => {
                safecrlf = match rec
                    .value
                    .as_deref()
                    .map(|v| v.to_ascii_lowercase())
                    .as_deref()
                {
                    Some("true" | "yes" | "on" | "1") | None => {
                        gix_filter::pipeline::CrlfRoundTripCheck::Fail
                    }
                    Some("warn") => gix_filter::pipeline::CrlfRoundTripCheck::Warn,
                    Some("false" | "no" | "off" | "0" | "") => {
                        gix_filter::pipeline::CrlfRoundTripCheck::Skip
                    }
                    _ => return Err("invalid core.safecrlf configuration".to_string()),
                };
            }
            _ => {}
        }
    }

    Ok(gix_filter::pipeline::Options {
        drivers: Vec::new(), // ADR-0008: never execute external clean/smudge/process filters!
        eol_config: gix_filter::eol::Configuration {
            auto_crlf: autocrlf,
            eol,
        },
        encodings_with_roundtrip_check: vec!["SHIFT-JIS".into()],
        crlf_roundtrip_check: safecrlf,
    })
}

/// Preflight every regular blob in `tree_id` against the target tree's own
/// `.gitattributes` (never the source workdir!) and the frozen prospective
/// config: refuses any external smudge/process filter and validates
/// `working-tree-encoding` roundtrip/convertibility BEFORE touching disk!
pub fn preflight_worktree_tree(
    repo: &gix::Repository,
    frozen_config: &[ConfigRecord],
    tree_id: gix::ObjectId,
) -> Result<(), String> {
    let external_filters = configured_external_filters(frozen_config);
    let filter_opts = safe_filter_options_from_records(frozen_config)?;
    let crlf_roundtrip_fail =
        filter_opts.crlf_roundtrip_check == gix_filter::pipeline::CrlfRoundTripCheck::Fail;
    let index = repo
        .index_from_tree(&tree_id)
        .map_err(|e| format!("preflight worktree index: {e}"))?;
    let mut attr_stack = repo
        .attributes_only(&index, AttrSource::IdMapping)
        .map_err(|e| format!("preflight worktree attributes: {e}"))?
        .detach();

    let mut pipeline =
        gix_filter::Pipeline::new(Default::default(), repo.object_hash(), filter_opts);
    let mut attr_outcome =
        attr_stack.selected_attribute_matches(["filter", "working-tree-encoding"]);

    for entry in index.entries() {
        let rela_path = entry.path(&index);
        validate_worktree_rel_path(rela_path.as_bytes())?;
        let mode = entry.mode;
        if mode != gix::index::entry::Mode::FILE && mode != gix::index::entry::Mode::FILE_EXECUTABLE
        {
            continue;
        }
        let platform = attr_stack
            .at_entry(rela_path, Some(EntryKind::Blob.into()), &repo.objects)
            .map_err(|e| format!("preflight attributes for '{}': {e}", rela_path))?;
        platform.matching_attributes(&mut attr_outcome);

        // 1. Refuse configured external smudge/process filters on this path.
        if let Some(driver) = matched_external_filter(
            &attr_outcome,
            &external_filters,
            ExternalFilterDirection::Smudge,
        ) {
            return Err(external_filter_error(rela_path, &driver));
        }

        // 2. Only decompress and convert blobs during preflight when
        //    `working-tree-encoding` is configured (including boolean Set/Unset,
        //    which gix-filter rejects) or `core.safecrlf` is set to fail.
        let needs_encoding_preflight = attr_outcome
            .iter_selected()
            .find(|m| m.assignment.name.as_str() == "working-tree-encoding")
            .is_some_and(|m| !matches!(m.assignment.state, attrs::StateRef::Unspecified));
        if !needs_encoding_preflight && !crlf_roundtrip_fail {
            continue;
        }

        let blob = repo
            .find_blob(entry.id)
            .map_err(|e| format!("read blob for '{}': {e}", rela_path))?;
        let converted = pipeline
            .convert_to_worktree(
                &blob.data,
                rela_path,
                &mut |p, out| {
                    if let Ok(entry) =
                        attr_stack.at_entry(p, Some(EntryKind::Blob.into()), &repo.objects)
                    {
                        entry.matching_attributes(out);
                    }
                },
                gix_filter::pipeline::convert::to_worktree::Options {
                    can_delay: gix_filter::driver::apply::Delay::Forbid,
                    unknown_encoding:
                        gix_filter::pipeline::convert::to_worktree::UnknownEncoding::Fail,
                },
            )
            .map_err(|e| format!("encoding/filter preflight failed for '{}': {e}", rela_path))?;
        if let gix_filter::pipeline::convert::ToWorktreeOutcome::Process(
            gix_filter::driver::apply::MaybeDelayed::Immediate(mut stream),
        ) = converted
        {
            let mut sink = Vec::new();
            std::io::Read::read_to_end(&mut stream, &mut sink)
                .map_err(|e| format!("encoding preflight failed for '{}': {e}", rela_path))?;
        }
    }
    Ok(())
}

/// Error returned by detached worktree setup when callers need to know whether
/// this invocation's own `mkdirat` created the admin registration directory.
#[derive(Debug)]
pub(crate) struct DetachedWorktreeSetupError {
    pub(crate) message: String,
    pub(crate) admin_created: bool,
}

impl DetachedWorktreeSetupError {
    fn without_admin(message: String) -> Self {
        Self {
            message,
            admin_created: false,
        }
    }

    fn with_admin(message: String) -> Self {
        Self {
            message,
            admin_created: true,
        }
    }
}

/// Add a linked detached worktree with explicit committer, matching `tasks`'s
/// `AddDetachedWorktreeWithCommitter` contract:
/// 1. Evaluates prospective configuration for `<commondir>/worktrees/<name>`
///    with NO branch (detached) — `includeIf.onbranch:task/<name>` does NOT fire,
///    `includeIf.gitdir:<commondir>/worktrees/<name>` DOES fire and is frozen!
/// 2. Validates committer signature, target tree filters & encodings BEFORE
///    calling `prepare_parent` or touching disk!
/// 3. Checks destination & registration collisions without ever removing
///    existing colliding paths!
/// 4. Directly registers detached `HEAD` (no transient `refs/heads/task/<name>`
///    branch needed in `gix`!), records reflog with the explicit admitted committer,
///    and materializes using the FROZEN prospective configuration!
/// 5. Retains evidence on post-write failure (never auto-deletes like `gix::add_worktree`).
pub fn add_detached_worktree_with_committer(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    destination: &Path,
    revision: gix::ObjectId,
    committer: &ActorSignature,
    prepare_parent: Option<&mut dyn FnMut() -> Result<(), String>>,
) -> Result<PathBuf, String> {
    add_detached_worktree_with_committer_and_config(
        opened,
        env,
        name,
        destination,
        revision,
        committer,
        None,
        prepare_parent,
    )
    .map_err(|e| e.message)
}

#[expect(
    clippy::too_many_arguments,
    reason = "explicit detached worktree setup parameters including committer, config override, and parent hook"
)]
pub(crate) fn add_detached_worktree_with_committer_and_config(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    destination: &Path,
    revision: gix::ObjectId,
    committer: &ActorSignature,
    config_override: Option<&[ConfigRecord]>,
    prepare_parent: Option<&mut dyn FnMut() -> Result<(), String>>,
) -> Result<PathBuf, DetachedWorktreeSetupError> {
    let c_name = validate_worktree_name(name).map_err(DetachedWorktreeSetupError::without_admin)?;
    committer
        .validate()
        .map_err(DetachedWorktreeSetupError::without_admin)?;

    let abs_dest = if destination.is_absolute() {
        lexically_clean(destination)
    } else {
        lexically_clean(
            &std::env::current_dir()
                .map_err(|e| DetachedWorktreeSetupError::without_admin(e.to_string()))?
                .join(destination),
        )
    };

    // 1. Validate revision is a commit and obtain its target tree.
    let commit = opened.repo.find_commit(revision).map_err(|e| {
        DetachedWorktreeSetupError::without_admin(format!("lookup detached target commit: {e}"))
    })?;
    let tree_id = commit
        .tree_id()
        .map_err(|e| DetachedWorktreeSetupError::without_admin(format!("read target tree: {e}")))?
        .detach();

    // 2. Evaluate and FREEZE prospective configuration for detached worktree `name`,
    //    or use the caller-supplied destination config override.
    let frozen_config = match config_override {
        Some(records) => {
            preflight_excludes_and_attributes(records, &opened.common_dir, env)
                .map_err(DetachedWorktreeSetupError::without_admin)?;
            records.to_vec()
        }
        None => prospective_worktree_config(opened, env, name, None)
            .map_err(DetachedWorktreeSetupError::without_admin)?,
    };
    let eval_repo = repo_with_effective_config(&opened.repo, &frozen_config, env)
        .map_err(DetachedWorktreeSetupError::without_admin)?;

    // 3. Preflight filters & encodings against target tree BEFORE any mutation!
    preflight_worktree_tree(&eval_repo, &frozen_config, tree_id)
        .map_err(DetachedWorktreeSetupError::without_admin)?;

    // 4. Anchor `<common_dir>`, validate `<common_dir>/worktrees`, and detect
    //    collisions BEFORE invoking `prepare_parent` or creating any directory.
    let common_fd = open_common_dir_fd(&opened.common_dir)
        .map_err(DetachedWorktreeSetupError::without_admin)?;
    let worktrees_parent = opened.common_dir.join("worktrees");
    let worktrees_fd_pre = validate_worktrees_parent_dir(&common_fd, &worktrees_parent)
        .map_err(DetachedWorktreeSetupError::without_admin)?;
    if fs::symlink_metadata(&abs_dest).is_ok() {
        return Err(DetachedWorktreeSetupError::without_admin(format!(
            "worktree destination already exists: {}",
            abs_dest.display()
        )));
    }
    let wt_admin = worktrees_parent.join(name);
    check_worktree_registration_absent(worktrees_fd_pre.as_ref(), &c_name, &wt_admin)
        .map_err(DetachedWorktreeSetupError::without_admin)?;
    drop(worktrees_fd_pre);

    // 5. Only now invoke prepare_parent (admission succeeded!).
    if let Some(prep) = prepare_parent {
        prep().map_err(DetachedWorktreeSetupError::without_admin)?;
    }

    // 6. Exclusively create destination and admin directories via anchored directory FDs
    //    (prevents symlink traversal and races without deleting collisions).
    let (worktrees_fd, worktrees_parent_existed) =
        ensure_worktrees_parent_dir(&common_fd, &worktrees_parent).map_err(|e| {
            DetachedWorktreeSetupError::without_admin(format!(
                "detached worktree setup failed: {e}"
            ))
        })?;
    let (dest_parent, dest_parent_fd, c_dest_name) = open_dest_parent_for_creation(&abs_dest)
        .map_err(|e| {
            DetachedWorktreeSetupError::without_admin(format!(
                "worktree destination creation failed (retained {}): {e}",
                abs_dest.display()
            ))
        })?;
    sys::mkdirat(&dest_parent_fd, &c_dest_name, 0o777).map_err(|e| {
        DetachedWorktreeSetupError::without_admin(format!(
            "worktree destination creation failed (retained {}): {e}",
            abs_dest.display()
        ))
    })?;
    let retain_dest_only = |e: String| {
        DetachedWorktreeSetupError::without_admin(format!(
            "detached worktree setup failed; inspect retained path {}: {e}",
            abs_dest.display()
        ))
    };
    let dest_fd = sys::openat_dir_nofollow(&dest_parent_fd, &c_dest_name)
        .map_err(|e| retain_dest_only(e.to_string()))?;

    // 7. Create the admin registration directory exclusively; track ownership
    //    from the moment our own `mkdirat` succeeds.
    sys::mkdirat(&worktrees_fd, &c_name, 0o777).map_err(|e| retain_dest_only(e.to_string()))?;
    let retain_admin = |err: String| {
        DetachedWorktreeSetupError::with_admin(format!(
            "detached worktree setup failed; inspect retained admin {} and path {}: {err}",
            wt_admin.display(),
            abs_dest.display()
        ))
    };
    let wt_admin_fd = sys::openat_dir_nofollow(&worktrees_fd, &c_name)
        .map_err(|e| retain_admin(e.to_string()))?;

    let reflog_line = log_all_ref_updates_enabled(&frozen_config).then(|| {
        let zero = opened.repo.object_hash().null();
        format!(
            "{zero} {revision} {}\tdetach integration candidate\n",
            committer.format_reflog_actor()
        )
    });
    let head_bytes = format!("{revision}\n");
    finish_worktree_setup(
        &eval_repo,
        &opened.common_dir,
        &worktrees_parent,
        &wt_admin,
        &abs_dest,
        dest_parent,
        worktrees_parent_existed,
        &common_fd,
        &worktrees_fd,
        &wt_admin_fd,
        &dest_parent_fd,
        &dest_fd,
        head_bytes.as_bytes(),
        reflog_line.as_deref().map(str::as_bytes),
        tree_id,
        &frozen_config,
    )
    .map_err(retain_admin)?;

    Ok(abs_dest)
}

/// Add a linked worktree attached to an existing local branch `refs/heads/...`.
pub fn add_attached_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    destination: &Path,
    branch: &str,
) -> Result<PathBuf, String> {
    if !branch.starts_with("refs/heads/") {
        return Err("worktree requires a fully qualified branch reference".to_string());
    }
    let c_name = validate_worktree_name(name)?;
    let abs_dest = if destination.is_absolute() {
        lexically_clean(destination)
    } else {
        lexically_clean(
            &std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(destination),
        )
    };
    let target =
        reference_exact(opened, branch).map_err(|e| format!("lookup worktree branch: {e}"))?;
    let commit_id = target
        .id
        .ok_or_else(|| "worktree branch must not be symbolic".to_string())?;
    let tree_id = opened
        .repo
        .find_commit(commit_id)
        .map_err(|e| format!("lookup branch commit: {e}"))?
        .tree_id()
        .map_err(|e| format!("read branch tree: {e}"))?
        .detach();

    let frozen_config = prospective_worktree_config(opened, env, name, Some(branch))?;
    let eval_repo = repo_with_effective_config(&opened.repo, &frozen_config, env)?;
    preflight_worktree_tree(&eval_repo, &frozen_config, tree_id)?;

    let common_fd = open_common_dir_fd(&opened.common_dir)?;
    let worktrees_parent = opened.common_dir.join("worktrees");
    let worktrees_fd_pre = validate_worktrees_parent_dir(&common_fd, &worktrees_parent)?;

    if let Some(existing) = find_branch_checkout(opened, branch)? {
        return Err(format!(
            "branch {branch} is already checked out at {}",
            existing.display()
        ));
    }

    if fs::symlink_metadata(&abs_dest).is_ok() {
        return Err(format!(
            "worktree destination already exists: {}",
            abs_dest.display()
        ));
    }
    let wt_admin = worktrees_parent.join(name);
    check_worktree_registration_absent(worktrees_fd_pre.as_ref(), &c_name, &wt_admin)?;
    drop(worktrees_fd_pre);

    let (worktrees_fd, worktrees_parent_existed) =
        ensure_worktrees_parent_dir(&common_fd, &worktrees_parent)?;

    let (dest_parent, dest_parent_fd, c_dest_name) = open_dest_parent_for_creation(&abs_dest)
        .map_err(|e| format!("create worktree dir: {e}"))?;
    sys::mkdirat(&dest_parent_fd, &c_dest_name, 0o777)
        .map_err(|e| format!("create worktree dir: {e}"))?;
    let dest_fd = sys::openat_dir_nofollow(&dest_parent_fd, &c_dest_name)
        .map_err(|e| format!("open worktree dir: {e}"))?;

    sys::mkdirat(&worktrees_fd, &c_name, 0o777)
        .map_err(|e| format!("create worktree admin dir: {e}"))?;
    let wt_admin_fd = sys::openat_dir_nofollow(&worktrees_fd, &c_name)
        .map_err(|e| format!("open worktree admin dir: {e}"))?;

    let reflog_line = log_all_ref_updates_enabled(&frozen_config).then(|| {
        let zero = opened.repo.object_hash().null();
        let actor = reflog_actor_from_records(&frozen_config);
        let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        format!(
            "{zero} {commit_id} {}\tcheckout: moving from {short_branch} to {short_branch}\n",
            actor.format_reflog_actor()
        )
    });
    let head_bytes = format!("ref: {branch}\n");
    finish_worktree_setup(
        &eval_repo,
        &opened.common_dir,
        &worktrees_parent,
        &wt_admin,
        &abs_dest,
        dest_parent,
        worktrees_parent_existed,
        &common_fd,
        &worktrees_fd,
        &wt_admin_fd,
        &dest_parent_fd,
        &dest_fd,
        head_bytes.as_bytes(),
        reflog_line.as_deref().map(str::as_bytes),
        tree_id,
        &frozen_config,
    )?;
    Ok(abs_dest)
}

#[expect(
    clippy::too_many_arguments,
    reason = "private helper threading already-opened directory FDs and verified paths through atomic finalization"
)]
fn finish_worktree_setup(
    eval_repo: &gix::Repository,
    common_dir: &Path,
    worktrees_parent: &Path,
    wt_admin: &Path,
    abs_dest: &Path,
    dest_parent: &Path,
    worktrees_parent_existed: bool,
    common_fd: &OwnedFd,
    worktrees_fd: &OwnedFd,
    wt_admin_fd: &OwnedFd,
    dest_parent_fd: &OwnedFd,
    dest_fd: &OwnedFd,
    head_contents: &[u8],
    reflog_line: Option<&[u8]>,
    tree_id: gix::ObjectId,
    frozen_config: &[ConfigRecord],
) -> Result<(), String> {
    let logs_dir = wt_admin.join("logs");
    let logs_fd = populate_worktree_admin_files(
        wt_admin_fd,
        wt_admin,
        dest_fd,
        abs_dest,
        head_contents,
        reflog_line,
    )?;

    sync_worktree_admin_dirs(
        (!worktrees_parent_existed).then_some((common_fd, common_dir)),
        (worktrees_fd, worktrees_parent),
        (wt_admin_fd, wt_admin),
        logs_fd.as_ref().map(|fd| (fd, logs_dir.as_path())),
        (dest_fd, abs_dest),
        Some((dest_parent_fd, dest_parent)),
    )?;
    drop(logs_fd);

    materialize_worktree_with_frozen_config(
        eval_repo,
        wt_admin_fd,
        wt_admin,
        dest_fd,
        tree_id,
        frozen_config,
    )
}

fn read_sparse_checkout_patterns_at(
    wt_admin_fd: &impl AsFd,
) -> Result<Option<Vec<u8>>, SafeFsError> {
    let info_fd = match sys::openat_dir_nofollow(wt_admin_fd, c"info") {
        Ok(fd) => fd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            return Err(SafeFsError::NotRegularFile);
        }
        Err(e) => return Err(SafeFsError::Io(e)),
    };
    match read_bounded_regular_file_at(&info_fd, c"sparse-checkout", 8 << 20) {
        Ok((patterns, _)) => Ok(Some(patterns)),
        Err(SafeFsError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_worktree_index_at(
    wt_admin_fd: &impl AsFd,
    wt_admin: &Path,
    index: gix::index::State,
) -> Result<(), String> {
    let index_path = wt_admin.join("index");
    let index_file = gix::index::File::from_state(index, index_path);

    let mut lock_file = sys::openat_create_excl_nofollow(wt_admin_fd, c"index.lock", 0o600)
        .map_err(|e| format!("write worktree index: lock index.lock: {e}"))?;
    let write_res = (|| -> Result<(), String> {
        let mut writer = std::io::BufWriter::with_capacity(64 * 1024, &mut lock_file);
        index_file
            .write_to(&mut writer, Default::default())
            .map_err(|e| format!("write worktree index: {e}"))?;
        writer
            .flush()
            .map_err(|e| format!("write worktree index: flush: {e}"))?;
        drop(writer);
        lock_file
            .sync_all()
            .map_err(|e| format!("write worktree index: sync index.lock: {e}"))?;
        Ok(())
    })();
    drop(lock_file);
    if let Err(err) = write_res {
        let _ = sys::unlinkat(wt_admin_fd, c"index.lock", false);
        return Err(err);
    }

    install_noreplace_at(wt_admin_fd, c"index.lock", c"index", "worktree index")
        .map_err(|e| format!("write worktree index: install index: {e}"))?;
    sync_dir_fd(wt_admin_fd, wt_admin)?;
    Ok(())
}

fn materialize_worktree_with_frozen_config(
    source_repo: &gix::Repository,
    wt_admin_fd: &impl AsFd,
    wt_admin: &Path,
    dest_fd: &impl AsFd,
    tree_id: gix::ObjectId,
    frozen_config: &[ConfigRecord],
) -> Result<(), String> {
    let mut index = source_repo
        .index_from_tree(&tree_id)
        .map_err(|e| format!("build new worktree index: {e}"))?;

    let filter_opts = safe_filter_options_from_records(frozen_config)?;
    let mut attr_stack = source_repo
        .attributes_only(&index, AttrSource::IdMapping)
        .map_err(|e| format!("build checkout attribute stack: {e}"))?
        .detach();
    let mut pipeline =
        gix_filter::Pipeline::new(Default::default(), source_repo.object_hash(), filter_opts);

    let filemode = last_bool_config(frozen_config, "core.filemode").unwrap_or(true);
    let symlinks = last_bool_config(frozen_config, "core.symlinks").unwrap_or(true);
    let ignore_case = last_bool_config(frozen_config, "core.ignorecase").unwrap_or(false);

    // Apply per-worktree sparse patterns if enabled on the new worktree,
    // anchored strictly to `wt_admin_fd`.
    let sparse_enabled = last_bool_config(frozen_config, "core.sparsecheckout").unwrap_or(false);
    if sparse_enabled {
        let sparse_path = wt_admin.join("info").join("sparse-checkout");
        match read_sparse_checkout_patterns_at(wt_admin_fd) {
            Ok(Some(patterns)) => {
                let cone =
                    last_bool_config(frozen_config, "core.sparsecheckoutcone").unwrap_or(false);
                let case = if ignore_case {
                    gix::glob::pattern::Case::Fold
                } else {
                    gix::glob::pattern::Case::Sensitive
                };
                gix::worktree::sparse::apply_patterns(
                    &mut index,
                    &patterns,
                    &sparse_path,
                    cone,
                    case,
                )
                .map_err(|e| format!("apply sparse patterns: {e}"))?;
            }
            Ok(None) => {}
            Err(e) => return Err(format!("read sparse-checkout patterns: {e}")),
        }
    }

    let mut buf = Vec::new();

    // Materialize every non-SKIP_WORKTREE entry strictly through `dest_fd`
    // using our frozen filter pipeline (guarantees the frozen config snapshot
    // controls CRLF/encodings even if an included file was overwritten after
    // admission, and keeps writes pinned to our verified destination FD).
    for idx in 0..index.entries().len() {
        let entry = &index.entries()[idx];
        if entry
            .flags
            .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        {
            continue;
        }
        let mode = entry.mode;
        let id = entry.id;
        let rela_path: BString = entry.path(&index).to_owned();
        if mode == gix::index::entry::Mode::COMMIT {
            ensure_worktree_empty_dir_at(dest_fd, rela_path.as_bytes(), false)?;
            continue;
        }
        let blob = source_repo
            .find_blob(id)
            .map_err(|e| format!("read blob '{}': {e}", rela_path))?;

        if mode == gix::index::entry::Mode::SYMLINK {
            if symlinks {
                write_worktree_symlink_at(dest_fd, rela_path.as_bytes(), &blob.data, false)?;
            } else {
                let meta =
                    write_worktree_file_at(dest_fd, rela_path.as_bytes(), &blob.data, false, None)?;
                index.entries_mut()[idx].stat = index_stat_from_metadata(&meta);
            }
        } else {
            buf.clear();
            let converted = pipeline
                .convert_to_worktree(
                    &blob.data,
                    rela_path.as_bstr(),
                    &mut |p: &BStr, out| {
                        if let Ok(e) = attr_stack.at_entry(
                            p,
                            Some(EntryKind::Blob.into()),
                            &source_repo.objects,
                        ) {
                            e.matching_attributes(out);
                        }
                    },
                    gix_filter::pipeline::convert::to_worktree::Options {
                        can_delay: gix_filter::driver::apply::Delay::Forbid,
                        unknown_encoding:
                            gix_filter::pipeline::convert::to_worktree::UnknownEncoding::Fail,
                    },
                )
                .map_err(|e| format!("filter '{}': {e}", rela_path))?;
            match converted {
                gix_filter::pipeline::convert::ToWorktreeOutcome::Unchanged(data) => {
                    buf.extend_from_slice(data);
                }
                gix_filter::pipeline::convert::ToWorktreeOutcome::Buffer(data) => {
                    buf.extend_from_slice(data);
                }
                gix_filter::pipeline::convert::ToWorktreeOutcome::Process(
                    gix_filter::driver::apply::MaybeDelayed::Immediate(mut stream),
                ) => {
                    std::io::Read::read_to_end(&mut stream, &mut buf)
                        .map_err(|e| format!("read filtered '{}': {e}", rela_path))?;
                }
                gix_filter::pipeline::convert::ToWorktreeOutcome::Process(
                    gix_filter::driver::apply::MaybeDelayed::Delayed(_),
                ) => {
                    return Err(format!("unexpected delayed filter for '{}'", rela_path));
                }
            }
            let perm = if filemode && mode == gix::index::entry::Mode::FILE_EXECUTABLE {
                Some(0o755)
            } else {
                None
            };
            let meta = write_worktree_file_at(dest_fd, rela_path.as_bytes(), &buf, false, perm)?;
            index.entries_mut()[idx].stat = index_stat_from_metadata(&meta);
        }
    }

    // Publish the index file strictly inside the verified `wt_admin_fd`.
    write_worktree_index_at(wt_admin_fd, wt_admin, index.into())
}

fn index_time_from_unix(secs: i64, nsecs: i64) -> gix::index::entry::stat::Time {
    if secs < 0 || !(0..1_000_000_000).contains(&nsecs) {
        return gix::index::entry::stat::Time::default();
    }
    gix::index::entry::stat::Time {
        secs: secs as u32,
        nsecs: nsecs as u32,
    }
}

fn index_stat_from_metadata(meta: &fs::Metadata) -> gix::index::entry::Stat {
    gix::index::entry::Stat {
        mtime: index_time_from_unix(meta.mtime(), meta.mtime_nsec()),
        ctime: index_time_from_unix(meta.ctime(), meta.ctime_nsec()),
        dev: meta.dev() as u32,
        ino: meta.ino() as u32,
        uid: meta.uid(),
        gid: meta.gid(),
        size: meta.len() as u32,
    }
}

fn format_path_line(prefix: &[u8], path: &Path) -> Vec<u8> {
    let raw = path.as_os_str().as_bytes();
    let mut out = Vec::with_capacity(prefix.len() + raw.len() + 1);
    out.extend_from_slice(prefix);
    out.extend_from_slice(raw);
    out.push(b'\n');
    out
}

fn validate_worktree_name(name: &str) -> Result<CString, String> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
    {
        return Err("invalid worktree name".to_string());
    }
    CString::new(name.as_bytes()).map_err(|_| "invalid worktree name".to_string())
}

fn open_common_dir_fd(common_dir: &Path) -> Result<OwnedFd, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(common_dir)
        .map_err(|e| format!("open common dir {}: {e}", common_dir.display()))?;
    Ok(OwnedFd::from(file))
}

fn open_dir_nofollow_fd(path: &Path) -> std::io::Result<OwnedFd> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    Ok(OwnedFd::from(file))
}

fn check_worktree_registration_absent(
    worktrees_fd: Option<&OwnedFd>,
    c_name: &CStr,
    wt_admin: &Path,
) -> Result<(), String> {
    let Some(parent_fd) = worktrees_fd else {
        return Ok(());
    };
    match sys::fstatat_nofollow(parent_fd, c_name) {
        Ok(Some(_)) => Err(format!(
            "worktree registration already exists: {}",
            wt_admin.display()
        )),
        Ok(None) => Ok(()),
        Err(e) => Err(format!(
            "inspect worktree registration {}: {e}",
            wt_admin.display()
        )),
    }
}

fn open_dest_parent_for_creation(abs_dest: &Path) -> Result<(&Path, OwnedFd, CString), String> {
    let dest_parent = abs_dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "missing destination parent directory".to_string())?;
    let dest_name = abs_dest
        .file_name()
        .ok_or_else(|| "missing destination directory name".to_string())?;
    let c_dest_name = CString::new(dest_name.as_bytes())
        .map_err(|_| "destination path contains NUL byte".to_string())?;
    let dest_parent_fd = open_dir_nofollow_fd(dest_parent).map_err(|e| e.to_string())?;
    Ok((dest_parent, dest_parent_fd, c_dest_name))
}

fn write_new_file_at(
    dir_fd: &impl AsFd,
    name: &CStr,
    display_path: &Path,
    data: &[u8],
) -> Result<(), String> {
    let mut f = sys::openat_create_excl_nofollow(dir_fd, name, 0o666)
        .map_err(|e| format!("create {}: {e}", display_path.display()))?;
    f.write_all(data)
        .map_err(|e| format!("write {}: {e}", display_path.display()))?;
    f.sync_all()
        .map_err(|e| format!("sync {}: {e}", display_path.display()))?;
    Ok(())
}

fn populate_worktree_admin_files(
    wt_admin_fd: &OwnedFd,
    wt_admin: &Path,
    dest_fd: &OwnedFd,
    abs_dest: &Path,
    head_contents: &[u8],
    reflog_line: Option<&[u8]>,
) -> Result<Option<OwnedFd>, String> {
    write_new_file_at(
        wt_admin_fd,
        c"commondir",
        &wt_admin.join("commondir"),
        b"../..\n",
    )?;
    let dot_git = abs_dest.join(".git");
    let gitdir_line = format_path_line(b"", &dot_git);
    write_new_file_at(
        wt_admin_fd,
        c"gitdir",
        &wt_admin.join("gitdir"),
        &gitdir_line,
    )?;
    write_new_file_at(
        dest_fd,
        c".git",
        &dot_git,
        &format_path_line(b"gitdir: ", wt_admin),
    )?;
    write_new_file_at(wt_admin_fd, c"HEAD", &wt_admin.join("HEAD"), head_contents)?;

    let logs_fd = if let Some(line) = reflog_line {
        let logs_dir = wt_admin.join("logs");
        sys::mkdirat(wt_admin_fd, c"logs", 0o777)
            .map_err(|e| format!("create worktree logs dir: {e}"))?;
        let logs_fd = sys::openat_dir_nofollow(wt_admin_fd, c"logs")
            .map_err(|e| format!("open worktree logs dir: {e}"))?;
        write_new_file_at(&logs_fd, c"HEAD", &logs_dir.join("HEAD"), line)?;
        Some(logs_fd)
    } else {
        None
    };

    Ok(logs_fd)
}

/// Check `<common_dir>/worktrees` relative to anchored `common_fd` without
/// following symlinks or mutating disk. Returns `Ok(Some(fd))` when it exists
/// as a real directory, `Ok(None)` when it does not exist yet, and an error
/// when it is a symlink or non-directory.
fn validate_worktrees_parent_dir(
    common_fd: &impl AsFd,
    worktrees_parent: &Path,
) -> Result<Option<OwnedFd>, String> {
    match sys::openat_dir_nofollow(common_fd, c"worktrees") {
        Ok(fd) => Ok(Some(fd)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => Err(format!(
            "worktrees directory {} is not a real directory",
            worktrees_parent.display()
        )),
        Err(e) => Err(format!(
            "inspect worktrees directory {}: {e}",
            worktrees_parent.display()
        )),
    }
}

/// Ensure `<common_dir>/worktrees` is a real directory under anchored
/// `common_fd`, creating it via `sys::mkdirat` and opening it via
/// `sys::openat_dir_nofollow` (never following symlinks) when absent. Returns
/// `Ok((fd, true))` when the directory already existed before this call and
/// `Ok((fd, false))` when it was newly created (or raced into existence, so
/// `<common_dir>` should be synced).
fn ensure_worktrees_parent_dir(
    common_fd: &impl AsFd,
    worktrees_parent: &Path,
) -> Result<(OwnedFd, bool), String> {
    if let Some(fd) = validate_worktrees_parent_dir(common_fd, worktrees_parent)? {
        return Ok((fd, true));
    }
    match sys::mkdirat(common_fd, c"worktrees", 0o777) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(format!(
                "create worktrees directory {}: {e}",
                worktrees_parent.display()
            ));
        }
    }
    match validate_worktrees_parent_dir(common_fd, worktrees_parent)? {
        Some(fd) => Ok((fd, false)),
        None => Err(format!(
            "create worktrees directory {}: entry disappeared after creation",
            worktrees_parent.display()
        )),
    }
}

fn sync_dir_fd(fd: &impl AsFd, display_path: &Path) -> Result<(), String> {
    crate::safe_fs::sync_dir_fd(fd, &display_path.display().to_string())
}

fn sync_worktree_admin_dirs_with<D, F>(
    common_dir: Option<(D, &Path)>,
    worktrees_parent: (D, &Path),
    wt_admin: (D, &Path),
    logs_dir: Option<(D, &Path)>,
    abs_dest: (D, &Path),
    dest_parent: Option<(D, &Path)>,
    mut sync_dir: F,
) -> Result<(), String>
where
    F: FnMut(D, &Path) -> Result<(), String>,
{
    sync_dir(abs_dest.0, abs_dest.1)?;
    if let Some((parent_fd, parent_path)) = dest_parent {
        sync_dir(parent_fd, parent_path)?;
    }
    if let Some((logs_fd, logs_path)) = logs_dir {
        sync_dir(logs_fd, logs_path)?;
    }
    sync_dir(wt_admin.0, wt_admin.1)?;
    sync_dir(worktrees_parent.0, worktrees_parent.1)?;
    if let Some((common_fd, common_path)) = common_dir {
        sync_dir(common_fd, common_path)?;
    }
    Ok(())
}

fn sync_worktree_admin_dirs(
    common_dir: Option<(&OwnedFd, &Path)>,
    worktrees_parent: (&OwnedFd, &Path),
    wt_admin: (&OwnedFd, &Path),
    logs_dir: Option<(&OwnedFd, &Path)>,
    abs_dest: (&OwnedFd, &Path),
    dest_parent: Option<(&OwnedFd, &Path)>,
) -> Result<(), String> {
    sync_worktree_admin_dirs_with(
        common_dir,
        worktrees_parent,
        wt_admin,
        logs_dir,
        abs_dest,
        dest_parent,
        sync_dir_fd,
    )
}

fn log_all_ref_updates_enabled(records: &[ConfigRecord]) -> bool {
    let mut result = true;
    for rec in records {
        if rec.key == "core.logallrefupdates" {
            match rec
                .value
                .as_deref()
                .map(|v| v.to_ascii_lowercase())
                .as_deref()
            {
                Some("always" | "normal") => result = true,
                _ => {
                    if let Ok(b) = parse_git_bool(rec.value.as_deref()) {
                        result = b;
                    }
                }
            }
        }
    }
    result
}

fn reflog_actor_from_records(records: &[ConfigRecord]) -> ActorSignature {
    let mut user_name: Option<String> = None;
    let mut user_email: Option<String> = None;
    let mut committer_name: Option<String> = None;
    let mut committer_email: Option<String> = None;
    for rec in records {
        match rec.key.as_str() {
            "user.name" => user_name = rec.value.clone(),
            "user.email" => user_email = rec.value.clone(),
            "committer.name" => committer_name = rec.value.clone(),
            "committer.email" => committer_email = rec.value.clone(),
            _ => {}
        }
    }
    let unix_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let offset_minutes = local_offset_minutes(unix_seconds);
    let candidate = ActorSignature {
        name: committer_name
            .or(user_name)
            .unwrap_or_else(|| "tasks".to_string()),
        email: committer_email
            .or(user_email)
            .unwrap_or_else(|| "tasks@localhost".to_string()),
        unix_seconds,
        offset_minutes,
    };
    if candidate.validate().is_ok() {
        candidate
    } else {
        ActorSignature {
            name: "tasks".to_string(),
            email: "tasks@localhost".to_string(),
            unix_seconds,
            offset_minutes,
        }
    }
}

fn last_bool_config(records: &[ConfigRecord], key: &str) -> Option<bool> {
    let mut result = None;
    for rec in records {
        if rec.key == key {
            if let Ok(b) = parse_git_bool(rec.value.as_deref()) {
                result = Some(b);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::ConfigScope;

    #[test]
    fn format_path_line_preserves_raw_non_utf8_bytes() {
        let raw_bytes = b"/tmp/wt-\xff-\xfe/checkout/.git";
        let path = Path::new(OsStr::from_bytes(raw_bytes));
        let gitdir_line = format_path_line(b"", path);
        assert_eq!(gitdir_line, b"/tmp/wt-\xff-\xfe/checkout/.git\n");
        let dot_git_line = format_path_line(b"gitdir: ", path);
        assert_eq!(dot_git_line, b"gitdir: /tmp/wt-\xff-\xfe/checkout/.git\n");
    }

    #[test]
    fn inspect_worktree_registration_preserves_non_utf8_gitdir_bytes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wt_admin = tmp.path().join("wt");
        fs::create_dir(&wt_admin).unwrap();
        let raw_target = b"/nonexistent/wt-\xff-\xfe/.git\n";
        fs::write(wt_admin.join("gitdir"), raw_target).unwrap();
        let (path, reason) = inspect_worktree_registration(&wt_admin);
        assert_eq!(path.as_os_str().as_bytes(), b"/nonexistent/wt-\xff-\xfe");
        assert_eq!(
            reason.as_deref(),
            Some("worktree checkout directory is missing")
        );
    }

    #[test]
    fn inspect_worktree_registration_rejects_non_path_gitdir_without_echoing_bytes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wt_admin = tmp.path().join("wt");
        fs::create_dir(&wt_admin).unwrap();

        for (payload, expected_reason) in [
            (
                b"SECRET_MULTILINE_CANARY\n/nonexistent/.git\n".as_slice(),
                "gitdir file contains newline",
            ),
            (
                b"SECRET_PLAIN_CANARY\n".as_slice(),
                "gitdir file does not reference a .git path",
            ),
        ] {
            fs::write(wt_admin.join("gitdir"), payload).unwrap();
            let (path, reason) = inspect_worktree_registration(&wt_admin);
            assert_eq!(path, wt_admin);
            assert_eq!(reason.as_deref(), Some(expected_reason));
            assert!(
                !path.display().to_string().contains("SECRET_"),
                "must not echo gitdir bytes in path: {}",
                path.display()
            );
            assert!(
                !reason.as_deref().unwrap_or("").contains("SECRET_"),
                "must not echo gitdir bytes in reason: {reason:?}"
            );
        }
    }

    #[test]
    fn read_symbolic_head_branch_rejects_symlink_and_non_regular_head() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let git_dir = tmp.path().join("gitdir");
        fs::create_dir(&git_dir).unwrap();
        let target = tmp.path().join("secret-head");
        fs::write(&target, b"ref: refs/heads/secret-branch\n").unwrap();

        symlink(&target, git_dir.join("HEAD")).unwrap();
        let err = read_symbolic_head_branch(&git_dir).unwrap_err();
        assert!(
            err.contains("not a regular file"),
            "expected symlink HEAD refusal, got: {err}"
        );
        assert!(
            !err.contains("secret-branch"),
            "must not echo symlink target contents: {err}"
        );

        fs::remove_file(git_dir.join("HEAD")).unwrap();
        fs::create_dir(git_dir.join("HEAD")).unwrap();
        let dir_err = read_symbolic_head_branch(&git_dir).unwrap_err();
        assert!(
            dir_err.contains("not a regular file"),
            "expected directory HEAD refusal, got: {dir_err}"
        );

        fs::remove_dir(git_dir.join("HEAD")).unwrap();
        fs::write(git_dir.join("HEAD"), b"ref: refs/heads/tasks\n").unwrap();
        assert_eq!(
            read_symbolic_head_branch(&git_dir).unwrap().as_deref(),
            Some("refs/heads/tasks")
        );
    }

    #[test]
    fn log_all_ref_updates_parses_git_values() {
        let rec = |v: &str| ConfigRecord {
            key: "core.logallrefupdates".to_string(),
            value: Some(v.to_string()),
            origin: None,
            scope: ConfigScope::Local,
        };
        assert!(log_all_ref_updates_enabled(&[]));
        assert!(!log_all_ref_updates_enabled(&[rec("false")]));
        assert!(log_all_ref_updates_enabled(&[rec("false"), rec("always")]));
        assert!(log_all_ref_updates_enabled(&[rec("false"), rec("normal")]));
        assert!(!log_all_ref_updates_enabled(&[rec("always"), rec("0")]));
    }

    #[test]
    fn write_new_file_at_and_sync_worktree_admin_dirs_enforce_durability_and_errors() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let common_dir = tmp.path().join(".git");
        let worktrees_parent = common_dir.join("worktrees");
        let wt_admin = worktrees_parent.join("wt");
        let logs_dir = wt_admin.join("logs");
        let abs_dest = tmp.path().join("checkout");
        fs::create_dir_all(&logs_dir).unwrap();
        fs::create_dir(&abs_dest).unwrap();

        let common_fd = open_common_dir_fd(&common_dir).unwrap();
        let worktrees_fd = sys::openat_dir_nofollow(&common_fd, c"worktrees").unwrap();
        let wt_admin_fd = sys::openat_dir_nofollow(&worktrees_fd, c"wt").unwrap();
        let logs_fd = sys::openat_dir_nofollow(&wt_admin_fd, c"logs").unwrap();
        let dest_parent_fd = open_dir_nofollow_fd(tmp.path()).unwrap();
        let dest_fd = open_dir_nofollow_fd(&abs_dest).unwrap();

        let head = wt_admin.join("HEAD");
        write_new_file_at(&wt_admin_fd, c"HEAD", &head, b"ref: refs/heads/main\n").unwrap();
        assert_eq!(fs::read(&head).unwrap(), b"ref: refs/heads/main\n");
        assert!(write_new_file_at(&wt_admin_fd, c"HEAD", &head, b"dup").is_err());

        // Existing live or dangling symlinks must be refused without touching targets.
        let outside_file = tmp.path().join("outside-file");
        fs::write(&outside_file, b"keep").unwrap();
        symlink(&outside_file, wt_admin.join("sym-live")).unwrap();
        assert!(
            write_new_file_at(
                &wt_admin_fd,
                c"sym-live",
                &wt_admin.join("sym-live"),
                b"overwrite"
            )
            .is_err()
        );
        assert_eq!(fs::read(&outside_file).unwrap(), b"keep");

        let dangling_target = tmp.path().join("dangling-target");
        symlink(&dangling_target, wt_admin.join("sym-dangling")).unwrap();
        assert!(
            write_new_file_at(
                &wt_admin_fd,
                c"sym-dangling",
                &wt_admin.join("sym-dangling"),
                b"create"
            )
            .is_err()
        );
        assert!(!dangling_target.exists());

        sync_worktree_admin_dirs(
            Some((&common_fd, &common_dir)),
            (&worktrees_fd, &worktrees_parent),
            (&wt_admin_fd, &wt_admin),
            Some((&logs_fd, &logs_dir)),
            (&dest_fd, &abs_dest),
            Some((&dest_parent_fd, tmp.path())),
        )
        .unwrap();

        // Sync borrows FDs without consuming them, so repeated syncs and *at ops remain valid.
        sync_worktree_admin_dirs(
            None,
            (&worktrees_fd, &worktrees_parent),
            (&wt_admin_fd, &wt_admin),
            None,
            (&dest_fd, &abs_dest),
            Some((&dest_parent_fd, tmp.path())),
        )
        .unwrap();
        assert_eq!(fs::read(&head).unwrap(), b"ref: refs/heads/main\n");

        // Missing or symlinked `abs_dest` parent fails closed before destination creation.
        let missing_parent_dest = tmp.path().join("missing-parent").join("checkout");
        assert!(open_dest_parent_for_creation(&missing_parent_dest).is_err());

        let outside_parent = tmp.path().join("outside-parent");
        fs::create_dir(&outside_parent).unwrap();
        let sym_parent = tmp.path().join("sym-parent");
        symlink(&outside_parent, &sym_parent).unwrap();
        assert!(open_dest_parent_for_creation(&sym_parent.join("checkout")).is_err());
    }

    #[test]
    fn sync_worktree_admin_dirs_syncs_dest_and_parent_before_registration_dirs() {
        let common_dir = Path::new("/repo/.git");
        let worktrees_parent = Path::new("/repo/.git/worktrees");
        let wt_admin = Path::new("/repo/.git/worktrees/wt");
        let logs_dir = Path::new("/repo/.git/worktrees/wt/logs");
        let dest_parent = Path::new("/repo/.agent-worktrees");
        let abs_dest = Path::new("/repo/.agent-worktrees/wt");

        let mut recorded = Vec::new();
        sync_worktree_admin_dirs_with(
            Some(((), common_dir)),
            ((), worktrees_parent),
            ((), wt_admin),
            Some(((), logs_dir)),
            ((), abs_dest),
            Some(((), dest_parent)),
            |_, dir| {
                recorded.push(dir.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            recorded,
            vec![
                abs_dest.to_path_buf(),
                dest_parent.to_path_buf(),
                logs_dir.to_path_buf(),
                wt_admin.to_path_buf(),
                worktrees_parent.to_path_buf(),
                common_dir.to_path_buf(),
            ]
        );

        let mut minimal = Vec::new();
        sync_worktree_admin_dirs_with(
            None,
            ((), worktrees_parent),
            ((), wt_admin),
            None,
            ((), abs_dest),
            Some(((), dest_parent)),
            |_, dir| {
                minimal.push(dir.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            minimal,
            vec![
                abs_dest.to_path_buf(),
                dest_parent.to_path_buf(),
                wt_admin.to_path_buf(),
                worktrees_parent.to_path_buf(),
            ]
        );

        // Omitting `dest_parent` skips straight to registration dirs.
        let mut order = Vec::new();
        sync_worktree_admin_dirs_with(
            None,
            ((), worktrees_parent),
            ((), wt_admin),
            None,
            ((), abs_dest),
            None,
            |_, dir| {
                order.push(dir.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            order,
            vec![
                abs_dest.to_path_buf(),
                wt_admin.to_path_buf(),
                worktrees_parent.to_path_buf(),
            ]
        );

        // Failure syncing `dest_parent` aborts before syncing `wt_admin`, `worktrees_parent`, or `common_dir`.
        let mut aborted = Vec::new();
        let err = sync_worktree_admin_dirs_with(
            Some(((), common_dir)),
            ((), worktrees_parent),
            ((), wt_admin),
            Some(((), logs_dir)),
            ((), abs_dest),
            Some(((), dest_parent)),
            |_, dir| {
                aborted.push(dir.to_path_buf());
                if dir == dest_parent {
                    Err("simulated dest_parent sync failure".to_string())
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(err.contains("simulated dest_parent sync failure"), "{err}");
        assert_eq!(
            aborted,
            vec![abs_dest.to_path_buf(), dest_parent.to_path_buf()]
        );
    }

    #[test]
    fn validate_and_ensure_worktrees_parent_dir_reject_symlinks_and_non_dirs() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let common_dir = tmp.path().join(".git");
        fs::create_dir(&common_dir).unwrap();
        let common_fd = open_common_dir_fd(&common_dir).unwrap();
        let worktrees_parent = common_dir.join("worktrees");

        // 1. Absent -> validate returns Ok(None) without creating it; ensure creates real dir.
        assert!(
            validate_worktrees_parent_dir(&common_fd, &worktrees_parent)
                .unwrap()
                .is_none()
        );
        assert!(!worktrees_parent.exists());
        let (_fd, existed) = ensure_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap();
        assert!(!existed);
        assert!(
            fs::symlink_metadata(&worktrees_parent)
                .unwrap()
                .file_type()
                .is_dir()
        );
        assert!(
            validate_worktrees_parent_dir(&common_fd, &worktrees_parent)
                .unwrap()
                .is_some()
        );
        let (_fd, existed) = ensure_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap();
        assert!(existed);
        fs::remove_dir(&worktrees_parent).unwrap();

        // 2. Symlink to existing outside directory -> rejected by both validate and ensure.
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &worktrees_parent).unwrap();
        let err = validate_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        let err = ensure_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        fs::remove_file(&worktrees_parent).unwrap();

        // 3. Dangling symlink -> rejected.
        symlink(tmp.path().join("missing-target"), &worktrees_parent).unwrap();
        let err = validate_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        let err = ensure_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        fs::remove_file(&worktrees_parent).unwrap();

        // 4. Regular file -> rejected.
        fs::write(&worktrees_parent, b"not-a-dir").unwrap();
        let err = validate_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        let err = ensure_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        fs::remove_file(&worktrees_parent).unwrap();

        // 5. FIFO -> rejected without blocking.
        crate::test_common::make_fifo(&worktrees_parent);
        let err = validate_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        let err = ensure_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
    }

    #[test]
    fn worktree_admin_creation_stays_pinned_to_dir_fds_across_symlink_swaps() {
        use crate::discovery::{OpenHooks, open_fail_closed};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        crate::test_git::run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("hello.txt"), b"hello world\n").unwrap();
        fs::create_dir(repo_dir.join("sub")).unwrap();
        fs::write(repo_dir.join("sub/nested.txt"), b"nested\n").unwrap();
        symlink("hello.txt", repo_dir.join("link.txt")).unwrap();
        crate::test_git::run_git(
            &repo_dir,
            &["add", "hello.txt", "sub/nested.txt", "link.txt"],
        );
        crate::test_git::run_git(&repo_dir, &["commit", "-m", "initial"]);

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let tree_id = opened
            .repo
            .head_commit()
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        let common_dir = opened.common_dir.clone();
        let common_fd = open_common_dir_fd(&common_dir).unwrap();
        let worktrees_parent = common_dir.join("worktrees");
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();

        // 1. Open `worktrees_fd`, then swap `<common_dir>/worktrees` AND `dest1` to symlinks
        //    pointing to `outside`. Admin population, sync, materialization, AND index
        //    installation must stay strictly on the pinned FDs and leave `outside` untouched.
        let (worktrees_fd, existed) =
            ensure_worktrees_parent_dir(&common_fd, &worktrees_parent).unwrap();
        assert!(!existed);

        let moved_worktrees = tmp.path().join("moved-worktrees");
        fs::rename(&worktrees_parent, &moved_worktrees).unwrap();
        symlink(&outside, &worktrees_parent).unwrap();

        let dest1 = tmp.path().join("dest1");
        fs::create_dir(&dest1).unwrap();
        let dest1_parent_fd = open_dir_nofollow_fd(tmp.path()).unwrap();
        let dest1_fd = open_dir_nofollow_fd(&dest1).unwrap();
        let moved_dest1 = tmp.path().join("moved-dest1");
        fs::rename(&dest1, &moved_dest1).unwrap();
        symlink(&outside, &dest1).unwrap();

        let wt1_display = worktrees_parent.join("wt1");
        sys::mkdirat(&worktrees_fd, c"wt1", 0o777).unwrap();
        let wt1_fd = sys::openat_dir_nofollow(&worktrees_fd, c"wt1").unwrap();
        let logs1_fd = populate_worktree_admin_files(
            &wt1_fd,
            &wt1_display,
            &dest1_fd,
            &dest1,
            b"ref: refs/heads/demo\n",
            Some(b"0000 1111 Tester <t@example.invalid> 0 +0000\tcheckout\n"),
        )
        .unwrap();
        let logs1_fd = logs1_fd.expect("logs fd created");

        sync_worktree_admin_dirs(
            Some((&common_fd, &common_dir)),
            (&worktrees_fd, &worktrees_parent),
            (&wt1_fd, &wt1_display),
            Some((&logs1_fd, &wt1_display.join("logs"))),
            (&dest1_fd, &dest1),
            Some((&dest1_parent_fd, tmp.path())),
        )
        .unwrap();
        drop(logs1_fd);

        materialize_worktree_with_frozen_config(
            &opened.repo,
            &wt1_fd,
            &wt1_display,
            &dest1_fd,
            tree_id,
            &opened.effective_records,
        )
        .unwrap();

        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "outside symlink target must remain empty across admin, materialization, and index writes"
        );
        let pinned_wt1 = moved_worktrees.join("wt1");
        assert_eq!(fs::read(pinned_wt1.join("commondir")).unwrap(), b"../..\n");
        assert_eq!(
            fs::read(pinned_wt1.join("HEAD")).unwrap(),
            b"ref: refs/heads/demo\n"
        );
        assert!(pinned_wt1.join("gitdir").is_file());
        assert!(pinned_wt1.join("logs/HEAD").is_file());
        assert!(pinned_wt1.join("index").is_file());
        assert!(!pinned_wt1.join("index.lock").exists());
        assert!(moved_dest1.join(".git").is_file());
        assert_eq!(
            fs::read(moved_dest1.join("hello.txt")).unwrap(),
            b"hello world\n"
        );
        assert_eq!(
            fs::read(moved_dest1.join("sub/nested.txt")).unwrap(),
            b"nested\n"
        );
        assert_eq!(
            fs::read_link(moved_dest1.join("link.txt")).unwrap(),
            Path::new("hello.txt")
        );

        // 2. Restore real `worktrees`, create and open `wt2`, then swap `wt2` to a symlink to
        //    `outside` before populating admin files, syncing, materializing, and writing index.
        fs::remove_file(&worktrees_parent).unwrap();
        fs::rename(&moved_worktrees, &worktrees_parent).unwrap();

        let common_fd2 = open_common_dir_fd(&common_dir).unwrap();
        let (worktrees_fd2, existed2) =
            ensure_worktrees_parent_dir(&common_fd2, &worktrees_parent).unwrap();
        assert!(existed2);
        sys::mkdirat(&worktrees_fd2, c"wt2", 0o777).unwrap();
        let wt2_fd = sys::openat_dir_nofollow(&worktrees_fd2, c"wt2").unwrap();

        let wt2_path = worktrees_parent.join("wt2");
        let moved_wt2 = tmp.path().join("moved-wt2");
        fs::rename(&wt2_path, &moved_wt2).unwrap();
        symlink(&outside, &wt2_path).unwrap();

        let dest2 = tmp.path().join("dest2");
        fs::create_dir(&dest2).unwrap();
        let dest2_fd = open_dir_nofollow_fd(&dest2).unwrap();
        let logs2_fd = populate_worktree_admin_files(
            &wt2_fd,
            &wt2_path,
            &dest2_fd,
            &dest2,
            b"0123456789abcdef0123456789abcdef01234567\n",
            Some(b"0000 0123 Tester <t@example.invalid> 0 +0000\tdetach\n"),
        )
        .unwrap();
        let logs2_fd = logs2_fd.expect("logs fd created");

        sync_worktree_admin_dirs(
            None,
            (&worktrees_fd2, &worktrees_parent),
            (&wt2_fd, &wt2_path),
            Some((&logs2_fd, &wt2_path.join("logs"))),
            (&dest2_fd, &dest2),
            Some((&dest1_parent_fd, tmp.path())),
        )
        .unwrap();
        drop(logs2_fd);

        materialize_worktree_with_frozen_config(
            &opened.repo,
            &wt2_fd,
            &wt2_path,
            &dest2_fd,
            tree_id,
            &opened.effective_records,
        )
        .unwrap();

        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "outside symlink target must remain empty when wt_admin is swapped"
        );
        assert_eq!(fs::read(moved_wt2.join("commondir")).unwrap(), b"../..\n");
        assert!(moved_wt2.join("gitdir").is_file());
        assert!(moved_wt2.join("HEAD").is_file());
        assert!(moved_wt2.join("logs/HEAD").is_file());
        assert!(moved_wt2.join("index").is_file());
        assert!(!moved_wt2.join("index.lock").exists());

        // 3. `write_worktree_index_at` refuses preexisting `index` or symlink at `index`
        //    without overwriting or leaving `index.lock` behind.
        let dup_index = opened.repo.index_from_tree(&tree_id).unwrap();
        let dup_err = write_worktree_index_at(&wt2_fd, &wt2_path, dup_index.into()).unwrap_err();
        assert!(dup_err.contains("install index"), "{dup_err}");
        assert!(!moved_wt2.join("index.lock").exists());

        let sym_admin = tmp.path().join("sym-index-admin");
        fs::create_dir(&sym_admin).unwrap();
        let victim_index = tmp.path().join("victim-index");
        fs::write(&victim_index, b"keep-victim\n").unwrap();
        symlink(&victim_index, sym_admin.join("index")).unwrap();
        let sym_admin_fd = open_dir_nofollow_fd(&sym_admin).unwrap();
        let sym_index = opened.repo.index_from_tree(&tree_id).unwrap();
        let sym_err =
            write_worktree_index_at(&sym_admin_fd, &sym_admin, sym_index.into()).unwrap_err();
        assert!(sym_err.contains("install index"), "{sym_err}");
        assert_eq!(fs::read(&victim_index).unwrap(), b"keep-victim\n");
        assert!(!sym_admin.join("index.lock").exists());

        // 4. `read_sparse_checkout_patterns_at` rejects symlinked `info` and `info/sparse-checkout`.
        symlink(&outside, moved_wt2.join("info")).unwrap();
        assert!(matches!(
            read_sparse_checkout_patterns_at(&wt2_fd),
            Err(SafeFsError::NotRegularFile)
        ));
    }

    #[test]
    fn index_stat_from_metadata_populates_all_fields_and_clamps_invalid_unix_times() {
        assert_eq!(
            index_time_from_unix(-1, 123),
            gix::index::entry::stat::Time::default()
        );
        assert_eq!(
            index_time_from_unix(100, -1),
            gix::index::entry::stat::Time::default()
        );
        assert_eq!(
            index_time_from_unix(100, 1_000_000_000),
            gix::index::entry::stat::Time::default()
        );
        assert_eq!(
            index_time_from_unix(1_700_000_000, 999_999_999),
            gix::index::entry::stat::Time {
                secs: 1_700_000_000,
                nsecs: 999_999_999,
            }
        );

        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("sample.txt");
        fs::write(&file, b"payload\n").unwrap();
        let meta = fs::symlink_metadata(&file).unwrap();
        let stat = index_stat_from_metadata(&meta);

        assert_ne!(stat, gix::index::entry::Stat::default());
        assert_eq!(stat.mtime.secs, meta.mtime() as u32);
        assert_eq!(stat.mtime.nsecs, meta.mtime_nsec() as u32);
        assert_eq!(stat.ctime.secs, meta.ctime() as u32);
        assert_eq!(stat.ctime.nsecs, meta.ctime_nsec() as u32);
        assert_eq!(stat.dev, meta.dev() as u32);
        assert_eq!(stat.ino, meta.ino() as u32);
        assert_eq!(stat.uid, meta.uid());
        assert_eq!(stat.gid, meta.gid());
        assert_eq!(stat.size, meta.len() as u32);
    }

    fn init_index_test_repo(tmp: &Path) -> (crate::discovery::OpenedRepository, gix::ObjectId) {
        use crate::discovery::{OpenHooks, open_fail_closed};

        let repo_dir = tmp.join("repo");
        fs::create_dir(&repo_dir).unwrap();
        crate::test_git::run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("hello.txt"), b"hello\n").unwrap();
        crate::test_git::run_git(&repo_dir, &["add", "hello.txt"]);
        crate::test_git::run_git(&repo_dir, &["commit", "-m", "init"]);

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let tree_id = opened
            .repo
            .head_commit()
            .unwrap()
            .tree_id()
            .unwrap()
            .detach();
        (opened, tree_id)
    }

    fn sorted_dir_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn write_worktree_index_at_installs_index_and_refuses_existing_targets_without_overwriting() {
        use std::io;
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let (opened, tree_id) = init_index_test_repo(tmp.path());
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let victim = outside.join("victim-index");
        fs::write(&victim, b"keep-victim\n").unwrap();
        let eexist_msg = io::Error::from_raw_os_error(libc::EEXIST).to_string();

        // 0. Fresh admin directory installs a valid index and leaves no index.lock.
        let dir_fresh = tmp.path().join("fresh");
        fs::create_dir(&dir_fresh).unwrap();
        let fd_fresh = open_dir_nofollow_fd(&dir_fresh).unwrap();
        let idx = opened.repo.index_from_tree(&tree_id).unwrap();
        write_worktree_index_at(&fd_fresh, &dir_fresh, idx.into()).unwrap();
        assert_eq!(sorted_dir_names(&dir_fresh), vec!["index"]);
        let parsed = gix::index::File::at(
            dir_fresh.join("index"),
            opened.repo.object_hash(),
            false,
            Default::default(),
        )
        .unwrap();
        assert!(parsed.entry_by_path("hello.txt".into()).is_some());

        // 1. Existing regular file at `index`.
        let dir_file = tmp.path().join("existing-file");
        fs::create_dir(&dir_file).unwrap();
        fs::write(dir_file.join("index"), b"original-index\n").unwrap();
        let fd_file = open_dir_nofollow_fd(&dir_file).unwrap();
        let idx = opened.repo.index_from_tree(&tree_id).unwrap();
        let err = write_worktree_index_at(&fd_file, &dir_file, idx.into()).unwrap_err();
        assert!(
            err.contains("install index") && err.contains(&eexist_msg),
            "{err}"
        );
        assert_eq!(
            fs::read(dir_file.join("index")).unwrap(),
            b"original-index\n"
        );
        assert_eq!(sorted_dir_names(&dir_file), vec!["index"]);

        // 2. Existing live symlink at `index`.
        let dir_live = tmp.path().join("existing-live-sym");
        fs::create_dir(&dir_live).unwrap();
        symlink(&victim, dir_live.join("index")).unwrap();
        let fd_live = open_dir_nofollow_fd(&dir_live).unwrap();
        let idx = opened.repo.index_from_tree(&tree_id).unwrap();
        let err = write_worktree_index_at(&fd_live, &dir_live, idx.into()).unwrap_err();
        assert!(
            err.contains("install index") && err.contains(&eexist_msg),
            "{err}"
        );
        assert_eq!(fs::read(&victim).unwrap(), b"keep-victim\n");
        assert_eq!(sorted_dir_names(&dir_live), vec!["index"]);

        // 3. Existing dangling symlink at `index`.
        let dir_dangling = tmp.path().join("existing-dangling-sym");
        fs::create_dir(&dir_dangling).unwrap();
        let missing_target = outside.join("missing-index");
        symlink(&missing_target, dir_dangling.join("index")).unwrap();
        let fd_dangling = open_dir_nofollow_fd(&dir_dangling).unwrap();
        let idx = opened.repo.index_from_tree(&tree_id).unwrap();
        let err = write_worktree_index_at(&fd_dangling, &dir_dangling, idx.into()).unwrap_err();
        assert!(
            err.contains("install index") && err.contains(&eexist_msg),
            "{err}"
        );
        assert!(!missing_target.exists());
        assert_eq!(sorted_dir_names(&dir_dangling), vec!["index"]);

        // 4. Existing directory at `index`.
        let dir_dir = tmp.path().join("existing-dir");
        fs::create_dir_all(dir_dir.join("index")).unwrap();
        let fd_dir = open_dir_nofollow_fd(&dir_dir).unwrap();
        let idx = opened.repo.index_from_tree(&tree_id).unwrap();
        let err = write_worktree_index_at(&fd_dir, &dir_dir, idx.into()).unwrap_err();
        assert!(
            err.contains("install index") && err.contains(&eexist_msg),
            "{err}"
        );
        assert!(dir_dir.join("index").is_dir());
        assert_eq!(sorted_dir_names(&dir_dir), vec!["index"]);

        // 5. Existing `index.lock` is refused without removing or overwriting it.
        let dir_lock = tmp.path().join("existing-lock");
        fs::create_dir(&dir_lock).unwrap();
        fs::write(dir_lock.join("index.lock"), b"held\n").unwrap();
        let fd_lock = open_dir_nofollow_fd(&dir_lock).unwrap();
        let idx = opened.repo.index_from_tree(&tree_id).unwrap();
        let err = write_worktree_index_at(&fd_lock, &dir_lock, idx.into()).unwrap_err();
        assert!(err.contains("lock index.lock"), "{err}");
        assert_eq!(fs::read(dir_lock.join("index.lock")).unwrap(), b"held\n");
        assert_eq!(sorted_dir_names(&dir_lock), vec!["index.lock"]);
    }

    fn eval_attrs(rules: &[u8], selected: &[&str], path: &str) -> attrs::search::Outcome {
        let mut search = attrs::Search::default();
        let mut collection = attrs::search::MetadataCollection::default();
        search
            .add_patterns_buffer(
                rules,
                PathBuf::from(".gitattributes"),
                None,
                &mut collection,
                false,
            )
            .unwrap();
        let mut out = attrs::search::Outcome::default();
        out.initialize_with_selection(&collection, selected);
        search.pattern_matching_relative_path(
            path.as_bytes().as_bstr(),
            gix::glob::pattern::Case::Sensitive,
            Some(false),
            &mut out,
        );
        out
    }

    fn filter_map(entries: &[(&str, &[&str])]) -> HashMap<String, HashSet<String>> {
        entries
            .iter()
            .map(|(driver, ops)| {
                (
                    (*driver).to_string(),
                    ops.iter().map(|op| (*op).to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn matched_external_filter_respects_direction_and_attribute_selection() {
        let rules = b"*.clean filter=onlyclean\n\
*.smudge filter=onlysmudge\n\
*.proc filter=procdrv\n\
*.unconf filter=other\n\
*.bool filter\n\
*.unset -filter\n";
        let filters = filter_map(&[
            ("onlyclean", &["clean"]),
            ("onlysmudge", &["smudge"]),
            ("procdrv", &["process"]),
        ]);
        let selected = &["text", "filter", "working-tree-encoding"];

        let clean_out = eval_attrs(rules, selected, "a.clean");
        assert_eq!(
            matched_external_filter(&clean_out, &filters, ExternalFilterDirection::Clean)
                .as_deref(),
            Some("onlyclean")
        );
        assert_eq!(
            matched_external_filter(&clean_out, &filters, ExternalFilterDirection::Smudge),
            None
        );

        let smudge_out = eval_attrs(rules, selected, "a.smudge");
        assert_eq!(
            matched_external_filter(&smudge_out, &filters, ExternalFilterDirection::Clean),
            None
        );
        assert_eq!(
            matched_external_filter(&smudge_out, &filters, ExternalFilterDirection::Smudge)
                .as_deref(),
            Some("onlysmudge")
        );

        let proc_out = eval_attrs(rules, selected, "a.proc");
        assert_eq!(
            matched_external_filter(&proc_out, &filters, ExternalFilterDirection::Clean).as_deref(),
            Some("procdrv")
        );
        assert_eq!(
            matched_external_filter(&proc_out, &filters, ExternalFilterDirection::Smudge)
                .as_deref(),
            Some("procdrv")
        );

        for path in ["a.unconf", "a.bool", "a.unset", "a.plain"] {
            let out = eval_attrs(rules, selected, path);
            assert_eq!(
                matched_external_filter(&out, &filters, ExternalFilterDirection::Clean),
                None,
                "unexpected Clean match for {path}"
            );
            assert_eq!(
                matched_external_filter(&out, &filters, ExternalFilterDirection::Smudge),
                None,
                "unexpected Smudge match for {path}"
            );
        }
    }

    #[test]
    fn external_filter_error_formats_standard_message() {
        assert_eq!(
            external_filter_error("dir/file.txt".as_bytes().as_bstr(), "lfs"),
            "path 'dir/file.txt' requires external filter 'lfs'; tasks does not execute external filters"
        );
    }
}
