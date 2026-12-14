use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use gix::attrs;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::filter::plumbing as gix_filter;
use gix::objs::tree::EntryKind;
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{
    ConfigRecord, ConfigScope, DiscoveryEnv, OpenedRepository, lexically_clean, parse_git_bool,
    preflight_excludes_and_attributes, prospective_worktree_config_with_rules,
    repo_with_effective_config,
};
use crate::info_rules::{ValidatedInfoRules, build_attributes_stack};
use crate::inspect::reference_exact;
use crate::safe_fs::{
    CreateExclusiveDirError, FileIdentity, MAX_COMMONDIR_BYTES, MAX_HEAD_BYTES, OwnedLockFile,
    SafeFsError, VerifiedDirIdentity, create_exclusive_dir_pinned_at, ensure_worktree_empty_dir_at,
    open_dir_nofollow_from_root, publish_staged_create_only_at, read_bounded_regular_file,
    read_bounded_regular_file_at, validate_worktree_rel_path, write_worktree_file_at,
    write_worktree_symlink_at,
};
use crate::sys::{self, EntryStat};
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
    pub fn validate(&self) -> Result<(), String> {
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

    pub fn format_reflog_actor(&self) -> String {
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
pub fn primary_worktree_path(opened: &OpenedRepository) -> Option<PathBuf> {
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
pub fn configured_external_filters(records: &[ConfigRecord]) -> HashMap<String, HashSet<String>> {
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

/// Build `gix_filter::pipeline::Options` strictly from frozen `ConfigRecord`s,
/// NEVER attaching external filter drivers (so no subprocess can ever be spawned).
pub fn safe_filter_options_from_records(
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
    let rules = preflight_excludes_and_attributes(
        frozen_config,
        repo.common_dir(),
        &DiscoveryEnv {
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        },
    )?;
    preflight_worktree_tree_with_rules(repo, frozen_config, &rules, tree_id)
}

fn preflight_worktree_tree_with_rules(
    repo: &gix::Repository,
    frozen_config: &[ConfigRecord],
    frozen_rules: &ValidatedInfoRules,
    tree_id: gix::ObjectId,
) -> Result<(), String> {
    let external_filters = configured_external_filters(frozen_config);
    let filter_opts = safe_filter_options_from_records(frozen_config)?;
    let crlf_roundtrip_fail =
        filter_opts.crlf_roundtrip_check == gix_filter::pipeline::CrlfRoundTripCheck::Fail;
    let index = repo
        .index_from_tree(&tree_id)
        .map_err(|e| format!("preflight worktree index: {e}"))?;
    let mut prepared = build_attributes_stack(repo, frozen_rules, &index, AttrSource::IdMapping)
        .map_err(|e| format!("preflight worktree attributes: {e}"))?;
    let objects = prepared.objects(repo);

    let mut pipeline =
        gix_filter::Pipeline::new(Default::default(), repo.object_hash(), filter_opts);
    let mut attr_outcome = prepared
        .stack
        .selected_attribute_matches(["filter", "working-tree-encoding"]);

    for entry in index.entries() {
        let rela_path = entry.path(&index);
        validate_worktree_rel_path(rela_path.as_bytes())?;
        let mode = entry.mode;
        if mode != gix::index::entry::Mode::FILE && mode != gix::index::entry::Mode::FILE_EXECUTABLE
        {
            continue;
        }
        let platform = prepared
            .stack
            .at_entry(rela_path, Some(EntryKind::Blob.into()), &objects)
            .map_err(|e| format!("preflight attributes for '{}': {e}", rela_path))?;
        platform.matching_attributes(&mut attr_outcome);

        let mut selected = attr_outcome.iter_selected();

        // 1. Refuse configured external smudge/process filters on this path.
        if let Some(filter_match) = selected.next() {
            if let attrs::StateRef::Value(val) = filter_match.assignment.state {
                let driver_name = val.as_bstr().to_str_lossy();
                if let Some(ops) = external_filters.get(driver_name.as_ref()) {
                    if ops.contains("smudge") || ops.contains("process") {
                        return Err(format!(
                            "path '{}' requires external filter '{}'; tasks does not execute external filters",
                            rela_path, driver_name
                        ));
                    }
                }
            }
        }

        // 2. Only decompress and convert blobs during preflight when
        //    `working-tree-encoding` is configured (including boolean Set/Unset,
        //    which gix-filter rejects) or `core.safecrlf` is set to fail.
        let needs_encoding_preflight = selected
            .next()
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
                        prepared
                            .stack
                            .at_entry(p, Some(EntryKind::Blob.into()), &objects)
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

/// Ownership and identity evidence for a worktree admin registration newly
/// created by a single worktree setup invocation. Used by callers that clean up
/// ephemeral worktree setup failures (such as `merge.rs::build_merge_commit`)
/// to prove they created the registration and that its directory and files
/// still match before removing it through the shared safe-removal boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CreatedWorktreeAdmin {
    pub(crate) common_dir: PathBuf,
    pub(crate) name: String,
    pub(crate) common_id: FileIdentity,
    pub(crate) worktrees_id: FileIdentity,
    pub(crate) admin_id: FileIdentity,
    pub(crate) expected_gitdir_line: Option<Vec<u8>>,
    pub(crate) gitdir_file_id: Option<FileIdentity>,
    pub(crate) head_file_id: Option<FileIdentity>,
}

/// Verified directory identities for a linked worktree's common directory,
/// admin registration (`<common_dir>/worktrees/<name>`), and checkout
/// directory, carried from setup through scratch admission and checked removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedWorktreeIdentity {
    pub(crate) common_dir: PathBuf,
    pub(crate) common_id: FileIdentity,
    pub(crate) admin: VerifiedDirIdentity,
    pub(crate) checkout: VerifiedDirIdentity,
}

/// Successful detached worktree setup result carrying both the caller-facing
/// checkout path and the verified checkout and admin directory identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CreatedWorktree {
    pub(crate) work_dir: PathBuf,
    pub(crate) identity: VerifiedWorktreeIdentity,
}

/// Error returned by detached worktree setup when callers need to know whether
/// this invocation created an admin registration (and its identity evidence).
#[derive(Debug)]
pub(crate) struct DetachedWorktreeSetupError {
    pub(crate) message: String,
    pub(crate) created_admin: Option<Box<CreatedWorktreeAdmin>>,
}

impl DetachedWorktreeSetupError {
    fn without_admin(message: String) -> Self {
        Self {
            message,
            created_admin: None,
        }
    }
}

/// Optional deterministic boundary hooks for testing creation-to-first-pin,
/// FD pinning, and final registration verification across concurrent
/// filesystem changes.
#[derive(Default)]
pub(crate) struct WorktreeSetupHooks<'a> {
    pub(crate) after_dest_create_before_pin: Option<&'a dyn Fn() -> Result<(), String>>,
    pub(crate) after_admin_create_before_pin: Option<&'a dyn Fn() -> Result<(), String>>,
    pub(crate) before_materialize: Option<&'a dyn Fn() -> Result<(), String>>,
    pub(crate) before_final_verify: Option<&'a dyn Fn() -> Result<(), String>>,
}

struct PinnedWorktreeSetup {
    common_fd: OwnedFd,
    common_stat: EntryStat,
    worktrees_fd: OwnedFd,
    worktrees_stat: EntryStat,
    c_name: CString,
    wt_admin_fd: OwnedFd,
    wt_admin_stat: EntryStat,
    canon_wt_admin: PathBuf,
    dest_parent_fd: OwnedFd,
    dest_parent_stat: EntryStat,
    c_dest_name: CString,
    dest_fd: OwnedFd,
    dest_stat: EntryStat,
    canon_dest: PathBuf,
}

struct PopulatedAdminFiles {
    commondir_id: FileIdentity,
    gitdir_id: FileIdentity,
    dot_git_id: FileIdentity,
    head_id: FileIdentity,
    logs_stat: Option<EntryStat>,
    logs_head_id: Option<FileIdentity>,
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
#[allow(clippy::too_many_arguments)]
pub fn add_detached_worktree_with_committer(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    destination: &Path,
    revision: gix::ObjectId,
    committer: &ActorSignature,
    prepare_parent: Option<&mut dyn FnMut() -> Result<(), String>>,
) -> Result<PathBuf, String> {
    add_detached_worktree_inner(
        opened,
        env,
        name,
        destination,
        revision,
        committer,
        None,
        prepare_parent,
        &WorktreeSetupHooks::default(),
    )
    .map(|created| created.work_dir)
    .map_err(|e| e.message)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn add_detached_worktree_with_committer_and_config_with_hooks(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    destination: &Path,
    revision: gix::ObjectId,
    committer: &ActorSignature,
    config_override: Option<&[ConfigRecord]>,
    prepare_parent: Option<&mut dyn FnMut() -> Result<(), String>>,
    hooks: &WorktreeSetupHooks<'_>,
) -> Result<CreatedWorktree, DetachedWorktreeSetupError> {
    add_detached_worktree_inner(
        opened,
        env,
        name,
        destination,
        revision,
        committer,
        config_override,
        prepare_parent,
        hooks,
    )
}

#[allow(clippy::too_many_arguments)]
fn add_detached_worktree_inner(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    destination: &Path,
    revision: gix::ObjectId,
    committer: &ActorSignature,
    config_override: Option<&[ConfigRecord]>,
    prepare_parent: Option<&mut dyn FnMut() -> Result<(), String>>,
    hooks: &WorktreeSetupHooks<'_>,
) -> Result<CreatedWorktree, DetachedWorktreeSetupError> {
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
    let (frozen_config, frozen_rules) = match config_override {
        Some(records) => (
            records.to_vec(),
            preflight_excludes_and_attributes(records, &opened.common_dir, env)
                .map_err(DetachedWorktreeSetupError::without_admin)?,
        ),
        None => prospective_worktree_config_with_rules(opened, env, name, None)
            .map_err(DetachedWorktreeSetupError::without_admin)?,
    };
    let eval_repo = repo_with_effective_config(&opened.repo, &frozen_config, env)
        .map_err(DetachedWorktreeSetupError::without_admin)?;

    // 3. Preflight filters & encodings against target tree BEFORE any mutation!
    preflight_worktree_tree_with_rules(&eval_repo, &frozen_config, &frozen_rules, tree_id)
        .map_err(DetachedWorktreeSetupError::without_admin)?;

    // 4. Anchor `<common_dir>`, validate `<common_dir>/worktrees`, and detect
    //    collisions BEFORE invoking `prepare_parent` or creating any directory.
    let common_fd = open_common_dir_fd(&opened.common_dir)
        .map_err(DetachedWorktreeSetupError::without_admin)?;
    let common_stat = stat_dir_fd(&common_fd, &opened.common_dir)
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
    //    (prevents symlink swaps and races without deleting collisions).
    let (worktrees_fd, worktrees_parent_existed) =
        ensure_worktrees_parent_dir(&common_fd, &worktrees_parent).map_err(|e| {
            DetachedWorktreeSetupError::without_admin(format!(
                "detached worktree setup failed: {e}"
            ))
        })?;
    let worktrees_stat = stat_dir_fd(&worktrees_fd, &worktrees_parent).map_err(|e| {
        DetachedWorktreeSetupError::without_admin(format!("detached worktree setup failed: {e}"))
    })?;
    verify_dir_entry_identity(&common_fd, c"worktrees", worktrees_stat, &worktrees_parent)
        .map_err(|e| {
            DetachedWorktreeSetupError::without_admin(format!(
                "detached worktree setup failed: {e}"
            ))
        })?;

    let (dest_parent, dest_parent_fd, dest_parent_stat, c_dest_name) =
        open_dest_parent_for_creation(&abs_dest).map_err(|e| {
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
    let created_dest = create_exclusive_dir_pinned_at(
        &dest_parent_fd,
        &dest_parent_fd,
        &c_dest_name,
        0o777,
        &abs_dest.display().to_string(),
        hooks.after_dest_create_before_pin,
    )
    .map_err(|err| match err {
        CreateExclusiveDirError::BeforeVisible(e) => {
            DetachedWorktreeSetupError::without_admin(format!(
                "worktree destination creation failed (retained {}): {e}",
                abs_dest.display()
            ))
        }
        CreateExclusiveDirError::AfterVisible { message, .. } => retain_dest_only(message),
    })?;
    let dest_fd = created_dest.dir_fd;
    let dest_stat = created_dest.stat;
    let canon_dest = canonicalize_and_verify_dir(&abs_dest, dest_stat, dest_parent_stat)
        .map_err(retain_dest_only)?;

    // 7. Establish and retain `wt_admin_fd` creation ownership before visibility
    //    (or retain the registration on error when fallback ownership is uncertain),
    //    then write administrative files.
    let retain_msg = |err: String| {
        format!(
            "detached worktree setup failed; inspect retained admin {} and path {}: {err}",
            wt_admin.display(),
            abs_dest.display()
        )
    };
    let make_created_admin = |stat: EntryStat| CreatedWorktreeAdmin {
        common_dir: opened.common_dir.clone(),
        name: name.to_owned(),
        common_id: FileIdentity {
            dev: common_stat.dev,
            ino: common_stat.ino,
        },
        worktrees_id: FileIdentity {
            dev: worktrees_stat.dev,
            ino: worktrees_stat.ino,
        },
        admin_id: FileIdentity {
            dev: stat.dev,
            ino: stat.ino,
        },
        expected_gitdir_line: None,
        gitdir_file_id: None,
        head_file_id: None,
    };
    let created_wt_admin = create_exclusive_dir_pinned_at(
        &common_fd,
        &worktrees_fd,
        &c_name,
        0o777,
        &wt_admin.display().to_string(),
        hooks.after_admin_create_before_pin,
    )
    .map_err(|err| match err {
        CreateExclusiveDirError::BeforeVisible(e) => retain_dest_only(e),
        CreateExclusiveDirError::AfterVisible {
            message,
            owned_stat,
        } => DetachedWorktreeSetupError {
            message: retain_msg(message),
            created_admin: owned_stat.map(|stat| Box::new(make_created_admin(stat))),
        },
    })?;
    let wt_admin_fd = created_wt_admin.dir_fd;
    let wt_admin_stat = created_wt_admin.stat;

    let mut created_admin = created_wt_admin
        .ownership_proven
        .then(|| make_created_admin(wt_admin_stat));
    let canon_wt_admin = match canonicalize_and_verify_dir(&wt_admin, wt_admin_stat, worktrees_stat)
    {
        Ok(canon) => canon,
        Err(e) => {
            return Err(DetachedWorktreeSetupError {
                message: retain_msg(e),
                created_admin: created_admin.map(Box::new),
            });
        }
    };

    let pinned = PinnedWorktreeSetup {
        common_fd,
        common_stat,
        worktrees_fd,
        worktrees_stat,
        c_name,
        wt_admin_fd,
        wt_admin_stat,
        canon_wt_admin,
        dest_parent_fd,
        dest_parent_stat,
        c_dest_name,
        dest_fd,
        dest_stat,
        canon_dest,
    };

    let reflog_line = log_all_ref_updates_enabled(&frozen_config).then(|| {
        let zero = opened.repo.object_hash().null();
        format!(
            "{zero} {revision} {}\tdetach integration candidate\n",
            committer.format_reflog_actor()
        )
    });
    let head_bytes = format!("{revision}\n");
    let canon_common = match finish_pinned_worktree_setup(
        &eval_repo,
        &opened.common_dir,
        &worktrees_parent,
        &wt_admin,
        &abs_dest,
        dest_parent,
        worktrees_parent_existed,
        &pinned,
        head_bytes.as_bytes(),
        reflog_line.as_deref().map(str::as_bytes),
        tree_id,
        &frozen_config,
        &frozen_rules,
        created_admin.as_mut(),
        hooks,
    ) {
        Ok(canon_common) => canon_common,
        Err(err) => {
            return Err(DetachedWorktreeSetupError {
                message: retain_msg(err),
                created_admin: created_admin.map(Box::new),
            });
        }
    };

    Ok(CreatedWorktree {
        work_dir: abs_dest,
        identity: VerifiedWorktreeIdentity {
            common_dir: canon_common,
            common_id: FileIdentity {
                dev: pinned.common_stat.dev,
                ino: pinned.common_stat.ino,
            },
            admin: VerifiedDirIdentity {
                canonical_path: pinned.canon_wt_admin,
                stat: pinned.wt_admin_stat,
                parent_stat: pinned.worktrees_stat,
            },
            checkout: VerifiedDirIdentity {
                canonical_path: pinned.canon_dest,
                stat: pinned.dest_stat,
                parent_stat: pinned.dest_parent_stat,
            },
        },
    })
}

/// Add a linked worktree attached to an existing local branch `refs/heads/...`.
pub fn add_attached_worktree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    destination: &Path,
    branch: &str,
) -> Result<PathBuf, String> {
    add_attached_worktree_with_hooks(
        opened,
        env,
        name,
        destination,
        branch,
        &WorktreeSetupHooks::default(),
    )
}

fn add_attached_worktree_with_hooks(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    destination: &Path,
    branch: &str,
    hooks: &WorktreeSetupHooks<'_>,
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

    let (frozen_config, frozen_rules) =
        prospective_worktree_config_with_rules(opened, env, name, Some(branch))?;
    let eval_repo = repo_with_effective_config(&opened.repo, &frozen_config, env)?;
    preflight_worktree_tree_with_rules(&eval_repo, &frozen_config, &frozen_rules, tree_id)?;

    let common_fd = open_common_dir_fd(&opened.common_dir)?;
    let common_stat = stat_dir_fd(&common_fd, &opened.common_dir)?;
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
    let worktrees_stat = stat_dir_fd(&worktrees_fd, &worktrees_parent)?;
    verify_dir_entry_identity(&common_fd, c"worktrees", worktrees_stat, &worktrees_parent)?;

    let (dest_parent, dest_parent_fd, dest_parent_stat, c_dest_name) =
        open_dest_parent_for_creation(&abs_dest)
            .map_err(|e| format!("create worktree dir: {e}"))?;
    let created_dest = create_exclusive_dir_pinned_at(
        &dest_parent_fd,
        &dest_parent_fd,
        &c_dest_name,
        0o777,
        &abs_dest.display().to_string(),
        hooks.after_dest_create_before_pin,
    )
    .map_err(|err| match err {
        CreateExclusiveDirError::BeforeVisible(e) => format!("create worktree dir: {e}"),
        CreateExclusiveDirError::AfterVisible { message, .. } => {
            format!("open worktree dir: {message}")
        }
    })?;
    let dest_fd = created_dest.dir_fd;
    let dest_stat = created_dest.stat;
    let canon_dest = canonicalize_and_verify_dir(&abs_dest, dest_stat, dest_parent_stat)?;

    let created_wt_admin = create_exclusive_dir_pinned_at(
        &common_fd,
        &worktrees_fd,
        &c_name,
        0o777,
        &wt_admin.display().to_string(),
        hooks.after_admin_create_before_pin,
    )
    .map_err(|err| match err {
        CreateExclusiveDirError::BeforeVisible(e) => format!("create worktree admin dir: {e}"),
        CreateExclusiveDirError::AfterVisible { message, .. } => {
            format!("open worktree admin dir: {message}")
        }
    })?;
    let wt_admin_fd = created_wt_admin.dir_fd;
    let wt_admin_stat = created_wt_admin.stat;
    let canon_wt_admin = canonicalize_and_verify_dir(&wt_admin, wt_admin_stat, worktrees_stat)?;

    let pinned = PinnedWorktreeSetup {
        common_fd,
        common_stat,
        worktrees_fd,
        worktrees_stat,
        c_name,
        wt_admin_fd,
        wt_admin_stat,
        canon_wt_admin,
        dest_parent_fd,
        dest_parent_stat,
        c_dest_name,
        dest_fd,
        dest_stat,
        canon_dest,
    };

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
    finish_pinned_worktree_setup(
        &eval_repo,
        &opened.common_dir,
        &worktrees_parent,
        &wt_admin,
        &abs_dest,
        dest_parent,
        worktrees_parent_existed,
        &pinned,
        head_bytes.as_bytes(),
        reflog_line.as_deref().map(str::as_bytes),
        tree_id,
        &frozen_config,
        &frozen_rules,
        None,
        hooks,
    )?;
    Ok(abs_dest)
}

#[allow(clippy::too_many_arguments)]
fn finish_pinned_worktree_setup(
    eval_repo: &gix::Repository,
    common_dir: &Path,
    worktrees_parent: &Path,
    wt_admin: &Path,
    abs_dest: &Path,
    dest_parent: &Path,
    worktrees_parent_existed: bool,
    pinned: &PinnedWorktreeSetup,
    head_contents: &[u8],
    reflog_line: Option<&[u8]>,
    tree_id: gix::ObjectId,
    frozen_config: &[ConfigRecord],
    frozen_rules: &ValidatedInfoRules,
    created_admin: Option<&mut CreatedWorktreeAdmin>,
    hooks: &WorktreeSetupHooks<'_>,
) -> Result<PathBuf, String> {
    let logs_dir = wt_admin.join("logs");
    let (admin_files, logs_fd) = populate_worktree_admin_files(
        &pinned.wt_admin_fd,
        wt_admin,
        &pinned.dest_fd,
        abs_dest,
        head_contents,
        reflog_line,
        created_admin,
    )?;

    sync_worktree_admin_dirs(
        (!worktrees_parent_existed).then_some((&pinned.common_fd, common_dir)),
        (&pinned.worktrees_fd, worktrees_parent),
        (&pinned.wt_admin_fd, wt_admin),
        logs_fd.as_ref().map(|fd| (fd, logs_dir.as_path())),
        (&pinned.dest_fd, abs_dest),
        Some((&pinned.dest_parent_fd, dest_parent)),
    )?;
    drop(logs_fd);

    if let Some(hook) = hooks.before_materialize {
        hook()?;
    }

    let index_id = materialize_worktree_with_frozen_config(
        eval_repo,
        &pinned.wt_admin_fd,
        wt_admin,
        &pinned.dest_fd,
        tree_id,
        frozen_config,
        frozen_rules,
    )?;

    if let Some(hook) = hooks.before_final_verify {
        hook()?;
    }

    verify_final_worktree_registrations(
        common_dir,
        wt_admin,
        abs_dest,
        pinned,
        &admin_files,
        head_contents,
        index_id,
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
) -> Result<FileIdentity, String> {
    let index_path = wt_admin.join("index");
    let index_file = gix::index::File::from_state(index, index_path);

    let lock = OwnedLockFile::acquire(
        wt_admin_fd,
        c"index.lock",
        0o600,
        "write worktree index: lock index.lock",
    )?;

    let index_id = publish_staged_create_only_at(
        wt_admin_fd,
        c"index",
        None,
        "worktree index",
        |file| {
            let mut writer = std::io::BufWriter::with_capacity(64 * 1024, file);
            index_file
                .write_to(&mut writer, Default::default())
                .map_err(|e| format!("write worktree index: {e}"))?;
            writer
                .flush()
                .map_err(|e| format!("write worktree index: flush: {e}"))?;
            Ok(())
        },
        || lock.verify_owned("verify index.lock"),
    )
    .map_err(|e| format!("write worktree index: install index: {e}"))?;

    lock.release("write worktree index: remove index.lock")?;
    sync_dir_fd(wt_admin_fd, wt_admin)?;
    Ok(index_id)
}

fn materialize_worktree_with_frozen_config(
    source_repo: &gix::Repository,
    wt_admin_fd: &impl AsFd,
    wt_admin: &Path,
    dest_fd: &impl AsFd,
    tree_id: gix::ObjectId,
    frozen_config: &[ConfigRecord],
    frozen_rules: &ValidatedInfoRules,
) -> Result<FileIdentity, String> {
    let mut index = source_repo
        .index_from_tree(&tree_id)
        .map_err(|e| format!("build new worktree index: {e}"))?;

    let filter_opts = safe_filter_options_from_records(frozen_config)?;
    let mut prepared =
        build_attributes_stack(source_repo, frozen_rules, &index, AttrSource::IdMapping)
            .map_err(|e| format!("build checkout attribute stack: {e}"))?;
    let objects = prepared.objects(source_repo);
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

    let should_interrupt = AtomicBool::new(false);
    let mut buf = Vec::new();
    let _ = &should_interrupt;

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
                        if let Ok(e) =
                            prepared
                                .stack
                                .at_entry(p, Some(EntryKind::Blob.into()), &objects)
                        {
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

fn stat_dir_fd(fd: &impl AsFd, display_path: &Path) -> Result<EntryStat, String> {
    match sys::fstatat_stat_nofollow(fd, c".") {
        Ok(Some(stat)) if stat.kind == sys::EntryKind::Dir => Ok(stat),
        Ok(_) => Err(format!(
            "{} is not a real directory",
            display_path.display()
        )),
        Err(e) => Err(format!("stat dir {}: {e}", display_path.display())),
    }
}

fn verify_dir_entry_identity(
    parent_fd: &impl AsFd,
    name: &CStr,
    expected: EntryStat,
    display_path: &Path,
) -> Result<(), String> {
    match sys::fstatat_stat_nofollow(parent_fd, name) {
        Ok(Some(stat)) if stat == expected => Ok(()),
        Ok(_) => Err(format!(
            "worktree directory identity changed: {}",
            display_path.display()
        )),
        Err(e) => Err(format!("inspect {}: {e}", display_path.display())),
    }
}

fn verify_regular_file_at(
    dir_fd: &impl AsFd,
    name: &CStr,
    expected_id: FileIdentity,
    expected_bytes: &[u8],
    max_bytes: u64,
    display_path: &Path,
) -> Result<(), String> {
    let (bytes, meta) = read_bounded_regular_file_at(dir_fd, name, max_bytes)
        .map_err(|e| format!("verify {}: {e}", display_path.display()))?;
    if FileIdentity::from_metadata(&meta) != expected_id || bytes != expected_bytes {
        return Err(format!(
            "worktree registration file changed: {}",
            display_path.display()
        ));
    }
    Ok(())
}

fn verify_regular_file_id_at(
    dir_fd: &impl AsFd,
    name: &CStr,
    expected: FileIdentity,
    display_path: &Path,
) -> Result<(), String> {
    match sys::fstatat_stat_nofollow(dir_fd, name) {
        Ok(Some(stat))
            if stat.kind == sys::EntryKind::File
                && stat.dev == expected.dev
                && stat.ino == expected.ino =>
        {
            Ok(())
        }
        Ok(_) => Err(format!(
            "worktree registration file changed: {}",
            display_path.display()
        )),
        Err(e) => Err(format!("inspect {}: {e}", display_path.display())),
    }
}

fn canonicalize_and_verify_dir(
    path: &Path,
    expected_stat: EntryStat,
    expected_parent_stat: EntryStat,
) -> Result<PathBuf, String> {
    let canon =
        fs::canonicalize(path).map_err(|e| format!("canonicalize {}: {e}", path.display()))?;
    let opened = open_dir_nofollow_from_root(&canon)
        .map_err(|e| format!("verify {}: {e}", path.display()))?;
    if opened.stat != expected_stat || opened.parent_stat != expected_parent_stat {
        return Err(format!(
            "worktree directory identity changed: {}",
            path.display()
        ));
    }
    Ok(canon)
}

fn open_dest_parent_for_creation(
    abs_dest: &Path,
) -> Result<(&Path, OwnedFd, EntryStat, CString), String> {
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
    let dest_parent_stat = stat_dir_fd(&dest_parent_fd, dest_parent)?;
    Ok((dest_parent, dest_parent_fd, dest_parent_stat, c_dest_name))
}

#[allow(clippy::too_many_arguments)]
fn verify_final_worktree_registrations(
    common_dir: &Path,
    wt_admin: &Path,
    abs_dest: &Path,
    pinned: &PinnedWorktreeSetup,
    admin_files: &PopulatedAdminFiles,
    expected_head_contents: &[u8],
    index_id: FileIdentity,
) -> Result<PathBuf, String> {
    // 1. Verify admin registration directory chain (`<common_dir>/worktrees/<name>`).
    let common_recheck = open_common_dir_fd(common_dir)?;
    if stat_dir_fd(&common_recheck, common_dir)? != pinned.common_stat {
        return Err(format!(
            "worktree common directory identity changed: {}",
            common_dir.display()
        ));
    }
    let canon_common = fs::canonicalize(common_dir)
        .map_err(|e| format!("canonicalize {}: {e}", common_dir.display()))?;
    let opened_common = open_dir_nofollow_from_root(&canon_common)
        .map_err(|e| format!("verify {}: {e}", common_dir.display()))?;
    if opened_common.stat != pinned.common_stat {
        return Err(format!(
            "worktree common directory identity changed: {}",
            common_dir.display()
        ));
    }
    let worktrees_parent = common_dir.join("worktrees");
    verify_dir_entry_identity(
        &common_recheck,
        c"worktrees",
        pinned.worktrees_stat,
        &worktrees_parent,
    )?;
    let worktrees_recheck =
        sys::openat_dir_nofollow(&common_recheck, c"worktrees").map_err(|e| {
            format!(
                "worktree registration parent changed {}: {e}",
                worktrees_parent.display()
            )
        })?;
    if stat_dir_fd(&worktrees_recheck, &worktrees_parent)? != pinned.worktrees_stat {
        return Err(format!(
            "worktree registration parent identity changed: {}",
            worktrees_parent.display()
        ));
    }
    verify_dir_entry_identity(
        &worktrees_recheck,
        &pinned.c_name,
        pinned.wt_admin_stat,
        wt_admin,
    )?;
    verify_dir_entry_identity(
        &pinned.worktrees_fd,
        &pinned.c_name,
        pinned.wt_admin_stat,
        wt_admin,
    )?;
    if stat_dir_fd(&pinned.wt_admin_fd, wt_admin)? != pinned.wt_admin_stat {
        return Err(format!(
            "worktree admin directory identity changed: {}",
            wt_admin.display()
        ));
    }
    let final_canon_admin =
        canonicalize_and_verify_dir(wt_admin, pinned.wt_admin_stat, pinned.worktrees_stat)?;
    if final_canon_admin != pinned.canon_wt_admin {
        return Err(format!(
            "worktree admin registration path changed: {}",
            wt_admin.display()
        ));
    }

    // 2. Verify admin registration files inside the pinned `wt_admin_fd`
    //    (proving `HEAD`, `gitdir`, `commondir`, and `index` remain co-located
    //    inside the verified admin directory with expected identities and contents).
    let expected_gitdir_line = format_path_line(b"", &abs_dest.join(".git"));
    verify_regular_file_at(
        &pinned.wt_admin_fd,
        c"commondir",
        admin_files.commondir_id,
        b"../..\n",
        MAX_COMMONDIR_BYTES,
        &wt_admin.join("commondir"),
    )?;
    verify_regular_file_at(
        &pinned.wt_admin_fd,
        c"gitdir",
        admin_files.gitdir_id,
        &expected_gitdir_line,
        MAX_COMMONDIR_BYTES,
        &wt_admin.join("gitdir"),
    )?;
    verify_regular_file_at(
        &pinned.wt_admin_fd,
        c"HEAD",
        admin_files.head_id,
        expected_head_contents,
        MAX_HEAD_BYTES,
        &wt_admin.join("HEAD"),
    )?;
    verify_regular_file_id_at(
        &pinned.wt_admin_fd,
        c"index",
        index_id,
        &wt_admin.join("index"),
    )?;
    if let (Some(logs_stat), Some(logs_head_id)) = (admin_files.logs_stat, admin_files.logs_head_id)
    {
        let logs_dir = wt_admin.join("logs");
        verify_dir_entry_identity(&pinned.wt_admin_fd, c"logs", logs_stat, &logs_dir)?;
        let logs_fd = sys::openat_dir_nofollow(&pinned.wt_admin_fd, c"logs")
            .map_err(|e| format!("verify {}: {e}", logs_dir.display()))?;
        if stat_dir_fd(&logs_fd, &logs_dir)? != logs_stat {
            return Err(format!(
                "worktree logs directory identity changed: {}",
                logs_dir.display()
            ));
        }
        verify_regular_file_id_at(&logs_fd, c"HEAD", logs_head_id, &logs_dir.join("HEAD"))?;
    }

    // 3. Verify destination checkout directory chain (`<abs_dest>` and `<abs_dest>/.git`).
    let dest_parent = abs_dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("missing destination parent for {}", abs_dest.display()))?;
    let dest_parent_recheck = open_dir_nofollow_fd(dest_parent).map_err(|e| {
        format!(
            "worktree destination parent changed {}: {e}",
            dest_parent.display()
        )
    })?;
    if stat_dir_fd(&dest_parent_recheck, dest_parent)? != pinned.dest_parent_stat {
        return Err(format!(
            "worktree destination parent identity changed: {}",
            dest_parent.display()
        ));
    }
    verify_dir_entry_identity(
        &dest_parent_recheck,
        &pinned.c_dest_name,
        pinned.dest_stat,
        abs_dest,
    )?;
    verify_dir_entry_identity(
        &pinned.dest_parent_fd,
        &pinned.c_dest_name,
        pinned.dest_stat,
        abs_dest,
    )?;
    if stat_dir_fd(&pinned.dest_fd, abs_dest)? != pinned.dest_stat {
        return Err(format!(
            "worktree destination directory identity changed: {}",
            abs_dest.display()
        ));
    }
    let dest_meta = fs::symlink_metadata(abs_dest).map_err(|e| {
        format!(
            "worktree destination identity changed {}: {e}",
            abs_dest.display()
        )
    })?;
    if !dest_meta.file_type().is_dir()
        || dest_meta.dev() != pinned.dest_stat.dev
        || dest_meta.ino() != pinned.dest_stat.ino
    {
        return Err(format!(
            "worktree destination directory identity changed: {}",
            abs_dest.display()
        ));
    }
    let final_canon_dest =
        canonicalize_and_verify_dir(abs_dest, pinned.dest_stat, pinned.dest_parent_stat)?;
    if final_canon_dest != pinned.canon_dest {
        return Err(format!(
            "worktree destination registration path changed: {}",
            abs_dest.display()
        ));
    }
    let expected_dot_git_line = format_path_line(b"gitdir: ", wt_admin);
    verify_regular_file_at(
        &pinned.dest_fd,
        c".git",
        admin_files.dot_git_id,
        &expected_dot_git_line,
        MAX_COMMONDIR_BYTES,
        &abs_dest.join(".git"),
    )?;

    Ok(canon_common)
}

fn write_new_file_at(
    dir_fd: &impl AsFd,
    name: &CStr,
    display_path: &Path,
    data: &[u8],
) -> Result<FileIdentity, String> {
    let mut f = sys::openat_create_excl_nofollow(dir_fd, name, 0o666)
        .map_err(|e| format!("create {}: {e}", display_path.display()))?;
    f.write_all(data)
        .map_err(|e| format!("write {}: {e}", display_path.display()))?;
    f.sync_all()
        .map_err(|e| format!("sync {}: {e}", display_path.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("stat {}: {e}", display_path.display()))?;
    Ok(FileIdentity::from_metadata(&meta))
}

fn populate_worktree_admin_files(
    wt_admin_fd: &OwnedFd,
    wt_admin: &Path,
    dest_fd: &OwnedFd,
    abs_dest: &Path,
    head_contents: &[u8],
    reflog_line: Option<&[u8]>,
    mut created_admin: Option<&mut CreatedWorktreeAdmin>,
) -> Result<(PopulatedAdminFiles, Option<OwnedFd>), String> {
    let commondir_id = write_new_file_at(
        wt_admin_fd,
        c"commondir",
        &wt_admin.join("commondir"),
        b"../..\n",
    )?;
    let dot_git = abs_dest.join(".git");
    let gitdir_line = format_path_line(b"", &dot_git);
    let gitdir_id = write_new_file_at(
        wt_admin_fd,
        c"gitdir",
        &wt_admin.join("gitdir"),
        &gitdir_line,
    )?;
    if let Some(admin) = created_admin.as_deref_mut() {
        admin.expected_gitdir_line = Some(gitdir_line);
        admin.gitdir_file_id = Some(gitdir_id);
    }
    let dot_git_id = write_new_file_at(
        dest_fd,
        c".git",
        &dot_git,
        &format_path_line(b"gitdir: ", wt_admin),
    )?;
    let head_id = write_new_file_at(wt_admin_fd, c"HEAD", &wt_admin.join("HEAD"), head_contents)?;
    if let Some(admin) = created_admin {
        admin.head_file_id = Some(head_id);
    }

    let (logs_fd, logs_stat, logs_head_id) = if let Some(line) = reflog_line {
        let logs_dir = wt_admin.join("logs");
        sys::mkdirat(wt_admin_fd, c"logs", 0o777)
            .map_err(|e| format!("create worktree logs dir: {e}"))?;
        let logs_fd = sys::openat_dir_nofollow(wt_admin_fd, c"logs")
            .map_err(|e| format!("open worktree logs dir: {e}"))?;
        let logs_stat = stat_dir_fd(&logs_fd, &logs_dir)?;
        verify_dir_entry_identity(wt_admin_fd, c"logs", logs_stat, &logs_dir)?;
        let logs_head_id = write_new_file_at(&logs_fd, c"HEAD", &logs_dir.join("HEAD"), line)?;
        (Some(logs_fd), Some(logs_stat), Some(logs_head_id))
    } else {
        (None, None, None)
    };

    Ok((
        PopulatedAdminFiles {
            commondir_id,
            gitdir_id,
            dot_git_id,
            head_id,
            logs_stat,
            logs_head_id,
        },
        logs_fd,
    ))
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
        let head_id =
            write_new_file_at(&wt_admin_fd, c"HEAD", &head, b"ref: refs/heads/main\n").unwrap();
        assert_eq!(
            head_id,
            FileIdentity::from_metadata(&fs::symlink_metadata(&head).unwrap())
        );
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
        verify_regular_file_id_at(&wt_admin_fd, c"HEAD", head_id, &head).unwrap();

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
        let (_admin_files1, logs1_fd) = populate_worktree_admin_files(
            &wt1_fd,
            &wt1_display,
            &dest1_fd,
            &dest1,
            b"ref: refs/heads/demo\n",
            Some(b"0000 1111 Tester <t@example.invalid> 0 +0000\tcheckout\n"),
            None,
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

        let index1_id = materialize_worktree_with_frozen_config(
            &opened.repo,
            &wt1_fd,
            &wt1_display,
            &dest1_fd,
            tree_id,
            &opened.effective_records,
            &opened.info_rules,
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
        assert_eq!(
            index1_id,
            FileIdentity::from_metadata(&fs::symlink_metadata(pinned_wt1.join("index")).unwrap())
        );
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
        let (_admin_files2, logs2_fd) = populate_worktree_admin_files(
            &wt2_fd,
            &wt2_path,
            &dest2_fd,
            &dest2,
            b"0123456789abcdef0123456789abcdef01234567\n",
            Some(b"0000 0123 Tester <t@example.invalid> 0 +0000\tdetach\n"),
            None,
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

        let index2_id = materialize_worktree_with_frozen_config(
            &opened.repo,
            &wt2_fd,
            &wt2_path,
            &dest2_fd,
            tree_id,
            &opened.effective_records,
            &opened.info_rules,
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
        assert_eq!(
            index2_id,
            FileIdentity::from_metadata(&fs::symlink_metadata(moved_wt2.join("index")).unwrap())
        );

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
    fn attached_and_detached_setup_stay_pinned_through_materialization_and_fail_closed_on_registration_swap()
     {
        use crate::discovery::{OpenHooks, open_fail_closed};
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        crate::test_git::run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("a.txt"), b"alpha\n").unwrap();
        crate::test_git::run_git(&repo_dir, &["add", "a.txt"]);
        crate::test_git::run_git(&repo_dir, &["commit", "-m", "init"]);
        crate::test_git::run_git(&repo_dir, &["branch", "b-dest-swap"]);
        crate::test_git::run_git(&repo_dir, &["branch", "b-head-swap"]);
        let tip = gix::ObjectId::from_hex(
            crate::test_git::run_git(&repo_dir, &["rev-parse", "HEAD"])
                .trim()
                .as_bytes(),
        )
        .unwrap();

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let committer = ActorSignature {
            name: "Tester".to_string(),
            email: "tester@example.invalid".to_string(),
            unix_seconds: 1_700_000_000,
            offset_minutes: 0,
        };
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();

        // 1. Detached setup: swapping `wt_admin` to a symlink before materialization keeps
        //    index pinned to original `HEAD` dir, leaves `outside` empty, and fails final verify.
        let det_dest = tmp.path().join("det-admin-swap");
        let det_admin = opened.common_dir.join("worktrees/det-admin-swap");
        let moved_det_admin = tmp.path().join("moved-det-admin");
        let swap_det_admin = || {
            fs::rename(&det_admin, &moved_det_admin).map_err(|e| e.to_string())?;
            symlink(&outside, &det_admin).map_err(|e| e.to_string())
        };
        let det_err = add_detached_worktree_with_committer_and_config_with_hooks(
            &opened,
            &env,
            "det-admin-swap",
            &det_dest,
            tip,
            &committer,
            None,
            None,
            &WorktreeSetupHooks {
                before_materialize: Some(&swap_det_admin),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            det_err.message.contains("inspect retained admin"),
            "expected retained-state message, got: {}",
            det_err.message
        );
        let created = det_err
            .created_admin
            .expect("detached error must carry created_admin ownership evidence");
        assert_eq!(
            created.admin_id,
            FileIdentity::from_metadata(&fs::symlink_metadata(&moved_det_admin).unwrap())
        );
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "outside must remain empty when detached wt_admin is swapped before materialization"
        );
        assert!(moved_det_admin.join("HEAD").is_file());
        assert!(moved_det_admin.join("index").is_file());
        assert!(det_dest.join("a.txt").is_file());
        fs::remove_file(&det_admin).unwrap();

        // 2. Attached setup: swapping `abs_dest` to a symlink before materialization keeps
        //    file writes pinned to original `dest_fd`, leaves `outside` empty, and fails final verify.
        let att_dest = tmp.path().join("att-dest-swap");
        let moved_att_dest = tmp.path().join("moved-att-dest");
        let swap_att_dest = || {
            fs::rename(&att_dest, &moved_att_dest).map_err(|e| e.to_string())?;
            symlink(&outside, &att_dest).map_err(|e| e.to_string())
        };
        let att_err = add_attached_worktree_with_hooks(
            &opened,
            &env,
            "att-dest-swap",
            &att_dest,
            "refs/heads/b-dest-swap",
            &WorktreeSetupHooks {
                before_materialize: Some(&swap_att_dest),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            att_err.contains("identity changed"),
            "expected final destination identity failure, got: {att_err}"
        );
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "outside must remain empty when attached abs_dest is swapped before materialization"
        );
        assert_eq!(fs::read(moved_att_dest.join("a.txt")).unwrap(), b"alpha\n");
        assert!(moved_att_dest.join(".git").is_file());
        assert!(
            opened
                .common_dir
                .join("worktrees/att-dest-swap/index")
                .is_file(),
            "retained admin registration should remain for inspection"
        );
        fs::remove_dir_all(opened.common_dir.join("worktrees/att-dest-swap")).unwrap();

        // 3. Attached setup: replacing `<wt_admin>/HEAD` before final verify fails closed.
        let att_dest2 = tmp.path().join("att-head-swap");
        let att_admin2 = opened.common_dir.join("worktrees/att-head-swap");
        let replace_head = || {
            fs::remove_file(att_admin2.join("HEAD")).map_err(|e| e.to_string())?;
            fs::write(att_admin2.join("HEAD"), b"ref: refs/heads/main\n").map_err(|e| e.to_string())
        };
        let head_err = add_attached_worktree_with_hooks(
            &opened,
            &env,
            "att-head-swap",
            &att_dest2,
            "refs/heads/b-head-swap",
            &WorktreeSetupHooks {
                before_final_verify: Some(&replace_head),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            head_err.contains("worktree registration file changed"),
            "expected HEAD identity failure, got: {head_err}"
        );
        fs::remove_dir_all(&att_admin2).unwrap();

        // 4. Detached setup: retargeting a symlink ancestor of `abs_dest` before final verify
        //    fails closed.
        let anc_a = tmp.path().join("anc-a");
        let anc_b = tmp.path().join("anc-b");
        fs::create_dir_all(anc_a.join("parent")).unwrap();
        fs::create_dir_all(anc_b.join("parent")).unwrap();
        let sym_anc = tmp.path().join("sym-anc");
        symlink(&anc_a, &sym_anc).unwrap();
        let det_anc_dest = sym_anc.join("parent/det-anc");
        let retarget_anc = || {
            fs::remove_file(&sym_anc).map_err(|e| e.to_string())?;
            symlink(&anc_b, &sym_anc).map_err(|e| e.to_string())
        };
        let anc_err = add_detached_worktree_with_committer_and_config_with_hooks(
            &opened,
            &env,
            "det-anc",
            &det_anc_dest,
            tip,
            &committer,
            None,
            None,
            &WorktreeSetupHooks {
                before_final_verify: Some(&retarget_anc),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            anc_err.message.contains("identity changed"),
            "expected ancestor retarget failure, got: {}",
            anc_err.message
        );
        assert!(!anc_b.join("parent/det-anc").exists());
        assert!(anc_a.join("parent/det-anc/a.txt").is_file());
        fs::remove_dir_all(opened.common_dir.join("worktrees/det-anc")).unwrap();

        // 5. Detached setup: overwriting `<dest>/.git` in-place (preserving inode) before
        //    final verify fails closed.
        let det_dotgit_dest = tmp.path().join("det-dotgit-edit");
        let overwrite_dotgit = || {
            fs::write(det_dotgit_dest.join(".git"), b"gitdir: /elsewhere\n")
                .map_err(|e| e.to_string())
        };
        let dotgit_err = add_detached_worktree_with_committer_and_config_with_hooks(
            &opened,
            &env,
            "det-dotgit-edit",
            &det_dotgit_dest,
            tip,
            &committer,
            None,
            None,
            &WorktreeSetupHooks {
                before_final_verify: Some(&overwrite_dotgit),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            dotgit_err
                .message
                .contains("worktree registration file changed"),
            "expected in-place .git overwrite failure, got: {}",
            dotgit_err.message
        );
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

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn write_worktree_index_at_publishes_via_protected_staging_without_hard_links() {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};
        use std::cell::Cell;
        use std::fs::File;
        use std::io;
        use std::os::unix::fs::PermissionsExt;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let (opened, tree_id) = init_index_test_repo(tmp.path());
        let wt_admin = tmp.path().join("wt-admin");
        fs::create_dir(&wt_admin).unwrap();
        let wt_admin_fd = open_dir_nofollow_fd(&wt_admin).unwrap();
        let wt_admin_id = FileIdentity::from_metadata(&fs::symlink_metadata(&wt_admin).unwrap());

        let rename_calls = Rc::new(Cell::new(0usize));
        let link_calls = Rc::new(Cell::new(0usize));
        let observed_stage_mode = Rc::new(Cell::new(0u32));
        let lock_held_at_publish = Rc::new(Cell::new(false));
        let synced_after_publish_and_unlock = Rc::new(Cell::new(false));

        let rename_calls_hook = Rc::clone(&rename_calls);
        let link_calls_hook = Rc::clone(&link_calls);
        let stage_mode_hook = Rc::clone(&observed_stage_mode);
        let lock_held_hook = Rc::clone(&lock_held_at_publish);
        let synced_hook = Rc::clone(&synced_after_publish_and_unlock);
        let wt_admin_sync = wt_admin.clone();

        // Platform simulation: `linkat` returns EOPNOTSUPP to simulate a filesystem
        // without hard-link support while native `renameat_noreplace` runs against
        // the real kernel/filesystem.
        let _guard = install(PublishTestHooks {
            before_publish: Some(Box::new(move |stage_fd, _c_tmp, parent_fd, _c_leaf| {
                let stage_file = File::from(stage_fd.try_clone_to_owned().unwrap());
                stage_mode_hook.set(stage_file.metadata().unwrap().permissions().mode() & 0o777);
                lock_held_hook.set(
                    sys::fstatat_nofollow(&parent_fd, c"index.lock")
                        .unwrap()
                        .is_some(),
                );
            })),
            renameat_noreplace: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                rename_calls_hook.set(rename_calls_hook.get() + 1);
                sys::renameat_noreplace(&old_dir, old_name, &new_dir, new_name)
            })),
            linkat: Some(Box::new(move |_old_dir, _old_name, _new_dir, _new_name| {
                link_calls_hook.set(link_calls_hook.get() + 1);
                Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
            })),
            sync_dir: Some(Box::new(move |dir_fd, _label| {
                let file = File::from(dir_fd.try_clone_to_owned().unwrap());
                let synced_id = FileIdentity::from_metadata(&file.metadata().unwrap());
                assert_eq!(synced_id, wt_admin_id);
                assert!(wt_admin_sync.join("index").is_file());
                assert!(!wt_admin_sync.join("index.lock").exists());
                assert_eq!(sorted_dir_names(&wt_admin_sync), vec!["index"]);
                synced_hook.set(true);
                file.sync_all()
            })),
            ..Default::default()
        });

        let index = opened.repo.index_from_tree(&tree_id).unwrap();
        let index_id = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap();

        assert_eq!(observed_stage_mode.get(), 0o700);
        assert!(lock_held_at_publish.get());
        assert_eq!(rename_calls.get(), 1);
        assert_eq!(link_calls.get(), 0);
        assert!(synced_after_publish_and_unlock.get());

        let meta = fs::symlink_metadata(wt_admin.join("index")).unwrap();
        assert_eq!(FileIdentity::from_metadata(&meta), index_id);
        assert_eq!(meta.nlink(), 1);
        assert_eq!(sorted_dir_names(&wt_admin), vec!["index"]);

        let parsed = gix::index::File::at(
            wt_admin.join("index"),
            opened.repo.object_hash(),
            false,
            Default::default(),
        )
        .unwrap();
        assert_eq!(parsed.entries().len(), 1);
        assert_eq!(parsed.entries()[0].path(&parsed), "hello.txt");
    }

    #[test]
    fn write_worktree_index_at_falls_back_to_linkat_and_fails_closed_when_both_unsupported() {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};
        use std::cell::Cell;
        use std::io;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let (opened, tree_id) = init_index_test_repo(tmp.path());

        // 1. When `renameat_noreplace` reports ENOTSUP, publication falls back to `linkat`.
        let wt_fallback = tmp.path().join("wt-fallback");
        fs::create_dir(&wt_fallback).unwrap();
        let wt_fallback_fd = open_dir_nofollow_fd(&wt_fallback).unwrap();
        let link_calls = Rc::new(Cell::new(0usize));
        let link_calls_hook = Rc::clone(&link_calls);
        {
            let _guard = install(PublishTestHooks {
                renameat_noreplace: Some(Box::new(|_, _, _, _| {
                    Err(io::Error::from_raw_os_error(libc::ENOTSUP))
                })),
                linkat: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                    link_calls_hook.set(link_calls_hook.get() + 1);
                    sys::linkat(&old_dir, old_name, &new_dir, new_name)
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let id = write_worktree_index_at(&wt_fallback_fd, &wt_fallback, index.into()).unwrap();
            let meta = fs::symlink_metadata(wt_fallback.join("index")).unwrap();
            assert_eq!(FileIdentity::from_metadata(&meta), id);
            assert_eq!(meta.nlink(), 1);
            assert_eq!(link_calls.get(), 1);
            assert_eq!(sorted_dir_names(&wt_fallback), vec!["index"]);
        }

        // 2. When both `renameat_noreplace` and `linkat` are unsupported, publication fails closed.
        let wt_unsupported = tmp.path().join("wt-unsupported");
        fs::create_dir(&wt_unsupported).unwrap();
        let wt_unsupported_fd = open_dir_nofollow_fd(&wt_unsupported).unwrap();
        {
            let _guard = install(PublishTestHooks {
                renameat_noreplace: Some(Box::new(|_, _, _, _| {
                    Err(io::Error::from_raw_os_error(libc::EINVAL))
                })),
                linkat: Some(Box::new(|_, _, _, _| {
                    Err(io::Error::from_raw_os_error(libc::EPERM))
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let err = write_worktree_index_at(&wt_unsupported_fd, &wt_unsupported, index.into())
                .unwrap_err();
            assert!(
                err.contains("does not support atomic create-only publication"),
                "{err}"
            );
            assert!(sorted_dir_names(&wt_unsupported).is_empty());
        }
    }

    #[test]
    fn write_worktree_index_at_enforces_source_identity_at_publication_boundary() {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};

        let tmp = tempfile::TempDir::new().unwrap();
        let (opened, tree_id) = init_index_test_repo(tmp.path());
        let wt_admin = tmp.path().join("wt-admin");
        let outside = tmp.path().join("outside");
        fs::create_dir(&wt_admin).unwrap();
        fs::create_dir(&outside).unwrap();
        let outside_file = outside.join("tampered-index");
        fs::write(&outside_file, b"attacker-index\n").unwrap();
        let wt_admin_fd = open_dir_nofollow_fd(&wt_admin).unwrap();

        // 1. Swapping staged file with a different regular file before publication fails closed.
        {
            let _guard = install(PublishTestHooks {
                before_publish: Some(Box::new(|stage_fd, c_tmp, _parent_fd, _c_leaf| {
                    sys::unlinkat(&stage_fd, c_tmp, false).unwrap();
                    let mut swapped =
                        sys::openat_create_excl_nofollow(&stage_fd, c_tmp, 0o600).unwrap();
                    swapped.write_all(b"tampered\n").unwrap();
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
            assert!(err.contains("source identity mismatch"), "{err}");
            assert!(sorted_dir_names(&wt_admin).is_empty());
        }

        // 2. Swapping staged file with a symlink before publication fails closed without touching target.
        {
            let target_c = CString::new(outside_file.as_os_str().as_bytes()).unwrap();
            let _guard = install(PublishTestHooks {
                before_publish: Some(Box::new(move |stage_fd, c_tmp, _parent_fd, _c_leaf| {
                    sys::unlinkat(&stage_fd, c_tmp, false).unwrap();
                    sys::symlinkat(&target_c, &stage_fd, c_tmp).unwrap();
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
            assert!(err.contains("source identity mismatch"), "{err}");
            assert!(sorted_dir_names(&wt_admin).is_empty());
            assert_eq!(fs::read(&outside_file).unwrap(), b"attacker-index\n");
        }

        // 3. TOCTOU swap placing an imposter file at `index` during publication is caught by
        //    post-publish identity verification while keeping our synced FD open.
        {
            let _guard = install(PublishTestHooks {
                renameat_noreplace: Some(Box::new(|stage_fd, c_tmp, parent_fd, c_leaf| {
                    sys::unlinkat(&stage_fd, c_tmp, false)?;
                    let mut imposter = sys::openat_create_excl_nofollow(&parent_fd, c_leaf, 0o600)?;
                    imposter.write_all(b"imposter-index\n")?;
                    Ok(())
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
            assert!(
                err.contains("verify published worktree index")
                    && err.contains("source identity mismatch"),
                "{err}"
            );
            // Staging dir and our owned `index.lock` were cleaned up; imposter `index` remains.
            assert_eq!(sorted_dir_names(&wt_admin), vec!["index"]);
            assert_eq!(
                fs::read(wt_admin.join("index")).unwrap(),
                b"imposter-index\n"
            );
            fs::remove_file(wt_admin.join("index")).unwrap();
        }

        // 4. Unlinking staged file before publication fails closed without leaving lock or staging dir.
        {
            let _guard = install(PublishTestHooks {
                before_publish: Some(Box::new(|stage_fd, c_tmp, _parent_fd, _c_leaf| {
                    sys::unlinkat(&stage_fd, c_tmp, false).unwrap();
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
            assert!(
                err.contains("entry disappeared before verification"),
                "{err}"
            );
            assert!(sorted_dir_names(&wt_admin).is_empty());
        }
    }

    #[test]
    fn write_worktree_index_at_enforces_lock_ownership_and_preserves_unowned_locks() {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};
        use std::cell::Cell;
        use std::io;
        use std::os::unix::fs::symlink;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let (opened, tree_id) = init_index_test_repo(tmp.path());
        let wt_admin = tmp.path().join("wt-admin");
        let outside = tmp.path().join("outside-lock-target");
        fs::create_dir(&wt_admin).unwrap();
        fs::write(&outside, b"keep-outside\n").unwrap();
        let wt_admin_fd = open_dir_nofollow_fd(&wt_admin).unwrap();

        // 1. Pre-existing `index.lock` (mutual exclusion with Git) fails closed and preserves it.
        fs::write(wt_admin.join("index.lock"), b"git-held-lock\n").unwrap();
        let pre_lock_id = FileIdentity::from_metadata(
            &fs::symlink_metadata(wt_admin.join("index.lock")).unwrap(),
        );
        let index = opened.repo.index_from_tree(&tree_id).unwrap();
        let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
        assert!(err.contains("lock index.lock"), "{err}");
        assert_eq!(
            FileIdentity::from_metadata(
                &fs::symlink_metadata(wt_admin.join("index.lock")).unwrap()
            ),
            pre_lock_id
        );
        assert_eq!(
            fs::read(wt_admin.join("index.lock")).unwrap(),
            b"git-held-lock\n"
        );
        assert!(!wt_admin.join("index").exists());
        fs::remove_file(wt_admin.join("index.lock")).unwrap();

        // 2. Pre-existing symlink at `index.lock` fails closed without touching symlink or target.
        symlink(&outside, wt_admin.join("index.lock")).unwrap();
        let index = opened.repo.index_from_tree(&tree_id).unwrap();
        let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
        assert!(err.contains("lock index.lock"), "{err}");
        assert!(
            fs::symlink_metadata(wt_admin.join("index.lock"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&outside).unwrap(), b"keep-outside\n");
        fs::remove_file(wt_admin.join("index.lock")).unwrap();

        // 3. Replacing `index.lock` at the publication boundary aborts publication and
        //    cleanup MUST NOT remove the unowned `index.lock`.
        let replaced_id = Rc::new(Cell::new(None));
        let replaced_id_hook = Rc::clone(&replaced_id);
        {
            let _guard = install(PublishTestHooks {
                before_publish: Some(Box::new(move |_stage_fd, _c_tmp, parent_fd, _c_leaf| {
                    sys::unlinkat(&parent_fd, c"index.lock", false).unwrap();
                    let mut other =
                        sys::openat_create_excl_nofollow(&parent_fd, c"index.lock", 0o600).unwrap();
                    other.write_all(b"other-git-lock\n").unwrap();
                    replaced_id_hook.set(Some(FileIdentity::from_metadata(
                        &other.metadata().unwrap(),
                    )));
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
            assert!(
                err.contains("verify index.lock") && err.contains("lock identity mismatch"),
                "{err}"
            );
            assert_eq!(sorted_dir_names(&wt_admin), vec!["index.lock"]);
            assert_eq!(
                FileIdentity::from_metadata(
                    &fs::symlink_metadata(wt_admin.join("index.lock")).unwrap()
                ),
                replaced_id.get().unwrap()
            );
            assert_eq!(
                fs::read(wt_admin.join("index.lock")).unwrap(),
                b"other-git-lock\n"
            );
            fs::remove_file(wt_admin.join("index.lock")).unwrap();
        }

        // 4. Removing `index.lock` at the publication boundary aborts publication.
        {
            let _guard = install(PublishTestHooks {
                before_publish: Some(Box::new(|_stage_fd, _c_tmp, parent_fd, _c_leaf| {
                    sys::unlinkat(&parent_fd, c"index.lock", false).unwrap();
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
            assert!(
                err.contains("verify index.lock") && err.contains("lock entry disappeared"),
                "{err}"
            );
            assert!(sorted_dir_names(&wt_admin).is_empty());
        }

        // 5. Replacing `index.lock` with a symlink between `renameat_noreplace` (ENOTSUP)
        //    and `linkat` fallback aborts BEFORE `linkat` runs and preserves the symlink.
        let fallback_link_calls = Rc::new(Cell::new(0usize));
        let fallback_link_hook = Rc::clone(&fallback_link_calls);
        let target_c = CString::new(outside.as_os_str().as_bytes()).unwrap();
        {
            let _guard = install(PublishTestHooks {
                renameat_noreplace: Some(Box::new(
                    move |_old_dir, _old_name, new_dir, _new_name| {
                        sys::unlinkat(&new_dir, c"index.lock", false).unwrap();
                        sys::symlinkat(&target_c, &new_dir, c"index.lock").unwrap();
                        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
                    },
                )),
                linkat: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                    fallback_link_hook.set(fallback_link_hook.get() + 1);
                    sys::linkat(&old_dir, old_name, &new_dir, new_name)
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
            assert!(
                err.contains("verify index.lock") && err.contains("lock identity mismatch"),
                "{err}"
            );
            assert_eq!(fallback_link_calls.get(), 0);
            assert_eq!(sorted_dir_names(&wt_admin), vec!["index.lock"]);
            assert!(
                fs::symlink_metadata(wt_admin.join("index.lock"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read(&outside).unwrap(), b"keep-outside\n");
            fs::remove_file(wt_admin.join("index.lock")).unwrap();
        }

        // 6. Replacing `index.lock` AFTER publication succeeds causes `release()` to fail
        //    without unlinking the unowned `index.lock`.
        let post_lock_id = Rc::new(Cell::new(None));
        let post_lock_hook = Rc::clone(&post_lock_id);
        {
            let _guard = install(PublishTestHooks {
                renameat_noreplace: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                    sys::renameat_noreplace(&old_dir, old_name, &new_dir, new_name)?;
                    sys::unlinkat(&new_dir, c"index.lock", false)?;
                    let mut post =
                        sys::openat_create_excl_nofollow(&new_dir, c"index.lock", 0o600)?;
                    post.write_all(b"post-publish-lock\n")?;
                    post_lock_hook.set(Some(FileIdentity::from_metadata(&post.metadata()?)));
                    Ok(())
                })),
                ..Default::default()
            });
            let index = opened.repo.index_from_tree(&tree_id).unwrap();
            let err = write_worktree_index_at(&wt_admin_fd, &wt_admin, index.into()).unwrap_err();
            assert!(
                err.contains("remove index.lock") && err.contains("lock identity mismatch"),
                "{err}"
            );
            assert_eq!(sorted_dir_names(&wt_admin), vec!["index", "index.lock"]);
            assert_eq!(
                FileIdentity::from_metadata(
                    &fs::symlink_metadata(wt_admin.join("index.lock")).unwrap()
                ),
                post_lock_id.get().unwrap()
            );
            assert_eq!(
                fs::read(wt_admin.join("index.lock")).unwrap(),
                b"post-publish-lock\n"
            );
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn write_worktree_index_at_refuses_existing_index_targets_without_overwriting() {
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};
        use std::cell::Cell;
        use std::io;
        use std::os::unix::fs::symlink;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let (opened, tree_id) = init_index_test_repo(tmp.path());
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let victim = outside.join("victim-index");
        fs::write(&victim, b"keep-victim\n").unwrap();

        let link_calls = Rc::new(Cell::new(0usize));
        let link_calls_hook = Rc::clone(&link_calls);
        let _guard = install(PublishTestHooks {
            linkat: Some(Box::new(move |_, _, _, _| {
                link_calls_hook.set(link_calls_hook.get() + 1);
                Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
            })),
            ..Default::default()
        });
        let eexist_msg = io::Error::from_raw_os_error(libc::EEXIST).to_string();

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

        assert_eq!(link_calls.get(), 0);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn attached_and_detached_worktrees_publish_index_without_hard_links_and_preserve_sync_order() {
        use crate::discovery::{OpenHooks, open_fail_closed};
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};
        use std::cell::{Cell, RefCell};
        use std::fs::File;
        use std::io;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        crate::test_git::run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("file.txt"), b"content\n").unwrap();
        crate::test_git::run_git(&repo_dir, &["add", "file.txt"]);
        crate::test_git::run_git(&repo_dir, &["commit", "-m", "init"]);
        crate::test_git::run_git(&repo_dir, &["branch", "wt-branch"]);
        let tip = gix::ObjectId::from_hex(
            crate::test_git::run_git(&repo_dir, &["rev-parse", "HEAD"])
                .trim()
                .as_bytes(),
        )
        .unwrap();

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let committer = ActorSignature {
            name: "Tester".to_string(),
            email: "tester@example.invalid".to_string(),
            unix_seconds: 1_700_000_000,
            offset_minutes: 0,
        };

        let rename_calls = Rc::new(Cell::new(0usize));
        let index_rename_calls = Rc::new(Cell::new(0usize));
        let link_calls = Rc::new(Cell::new(0usize));
        let synced_labels: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        let rename_calls_hook = Rc::clone(&rename_calls);
        let index_rename_calls_hook = Rc::clone(&index_rename_calls);
        let link_calls_hook = Rc::clone(&link_calls);
        let synced_labels_hook = Rc::clone(&synced_labels);

        // Platform simulation: `linkat` returns EOPNOTSUPP while native
        // `renameat_noreplace` publishes checkout/admin dirs and indexes for
        // both attached and detached worktrees.
        let _guard = install(PublishTestHooks {
            renameat_noreplace: Some(Box::new(move |old_dir, old_name, new_dir, new_name| {
                rename_calls_hook.set(rename_calls_hook.get() + 1);
                if new_name == c"index" {
                    index_rename_calls_hook.set(index_rename_calls_hook.get() + 1);
                }
                sys::renameat_noreplace(&old_dir, old_name, &new_dir, new_name)
            })),
            linkat: Some(Box::new(move |_old_dir, _old_name, _new_dir, _new_name| {
                link_calls_hook.set(link_calls_hook.get() + 1);
                Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
            })),
            sync_dir: Some(Box::new(move |dir_fd, label| {
                synced_labels_hook.borrow_mut().push(label.to_owned());
                let file = File::from(dir_fd.try_clone_to_owned().unwrap());
                file.sync_all()
            })),
            ..Default::default()
        });

        // 1. Attached worktree.
        let att_dest = tmp.path().join("attached-wt");
        let att_admin = opened.common_dir.join("worktrees/attached-wt");
        add_attached_worktree(
            &opened,
            &env,
            "attached-wt",
            &att_dest,
            "refs/heads/wt-branch",
        )
        .unwrap();
        assert_eq!(index_rename_calls.get(), 1);
        assert_eq!(rename_calls.get(), 3);
        assert_eq!(link_calls.get(), 0);
        assert_eq!(fs::read(att_dest.join("file.txt")).unwrap(), b"content\n");
        assert!(att_admin.join("index").is_file());
        assert!(!att_admin.join("index.lock").exists());
        assert_eq!(
            *synced_labels.borrow(),
            vec![
                att_dest.display().to_string(),
                tmp.path().display().to_string(),
                att_admin.join("logs").display().to_string(),
                att_admin.display().to_string(),
                opened.common_dir.join("worktrees").display().to_string(),
                opened.common_dir.display().to_string(),
                att_admin.display().to_string(),
            ]
        );
        let att_status = crate::test_git::run_git(&att_dest, &["status", "--porcelain"]);
        assert!(
            att_status.is_empty(),
            "expected clean attached worktree, got: {att_status}"
        );

        // 2. Detached worktree.
        synced_labels.borrow_mut().clear();
        let det_dest = tmp.path().join("detached-wt");
        let det_admin = opened.common_dir.join("worktrees/detached-wt");
        add_detached_worktree_with_committer(
            &opened,
            &env,
            "detached-wt",
            &det_dest,
            tip,
            &committer,
            None,
        )
        .unwrap();
        assert_eq!(index_rename_calls.get(), 2);
        assert_eq!(rename_calls.get(), 6);
        assert_eq!(link_calls.get(), 0);
        assert_eq!(fs::read(det_dest.join("file.txt")).unwrap(), b"content\n");
        assert!(det_admin.join("index").is_file());
        assert!(!det_admin.join("index.lock").exists());
        assert_eq!(
            *synced_labels.borrow(),
            vec![
                det_dest.display().to_string(),
                tmp.path().display().to_string(),
                det_admin.join("logs").display().to_string(),
                det_admin.display().to_string(),
                opened.common_dir.join("worktrees").display().to_string(),
                det_admin.display().to_string(),
            ]
        );
        let det_status = crate::test_git::run_git(&det_dest, &["status", "--porcelain"]);
        assert!(
            det_status.is_empty(),
            "expected clean detached worktree, got: {det_status}"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn detached_setup_creation_to_first_pin_proves_ownership_before_visibility_and_rejects_post_publish_swap()
     {
        use crate::discovery::{OpenHooks, open_fail_closed};
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};
        use std::cell::Cell;
        use std::rc::Rc;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        crate::test_git::run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("a.txt"), b"alpha\n").unwrap();
        crate::test_git::run_git(&repo_dir, &["add", "a.txt"]);
        crate::test_git::run_git(&repo_dir, &["commit", "-m", "init"]);
        let tip = gix::ObjectId::from_hex(
            crate::test_git::run_git(&repo_dir, &["rev-parse", "HEAD"])
                .trim()
                .as_bytes(),
        )
        .unwrap();

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let committer = ActorSignature {
            name: "Tester".to_string(),
            email: "tester@example.invalid".to_string(),
            unix_seconds: 1_700_000_000,
            offset_minutes: 0,
        };

        // 1. Successful detached setup stages admin dir invisibly before publish and
        //    returns verified checkout and admin identities matching on-disk inodes.
        let saw_unlisted_before_publish = Rc::new(Cell::new(false));
        let saw_hook = Rc::clone(&saw_unlisted_before_publish);
        let opened_common = opened.common_dir.clone();
        let ok_dest = tmp.path().join("det-ok");
        let created = {
            let _guard = install(PublishTestHooks {
                before_publish: Some(Box::new(move |_stage_fd, _c_tmp, _parent_fd, c_leaf| {
                    if c_leaf == c"det-ok" {
                        let admin = opened_common.join("worktrees/det-ok");
                        saw_hook.set(!admin.exists());
                    }
                })),
                ..Default::default()
            });
            add_detached_worktree_with_committer_and_config_with_hooks(
                &opened,
                &env,
                "det-ok",
                &ok_dest,
                tip,
                &committer,
                None,
                None,
                &WorktreeSetupHooks::default(),
            )
            .unwrap()
        };
        assert!(saw_unlisted_before_publish.get());
        assert_eq!(created.work_dir, ok_dest);
        let dest_meta = fs::symlink_metadata(&ok_dest).unwrap();
        let admin_path = opened.common_dir.join("worktrees/det-ok");
        let admin_meta = fs::symlink_metadata(&admin_path).unwrap();
        assert_eq!(created.identity.checkout.stat.dev, dest_meta.dev());
        assert_eq!(created.identity.checkout.stat.ino, dest_meta.ino());
        assert_eq!(created.identity.admin.stat.dev, admin_meta.dev());
        assert_eq!(created.identity.admin.stat.ino, admin_meta.ino());

        // 2. Swapping `<common_dir>/worktrees/<name>` immediately after creation (before
        //    first binding verification) fails closed before writing any admin files,
        //    and `created_admin` carries OUR original staged inode (never the replacement's).
        let swap_dest = tmp.path().join("det-swap");
        let swap_admin = opened.common_dir.join("worktrees/det-swap");
        let moved_orig = tmp.path().join("moved-orig-admin");
        let swap_after_create = || {
            fs::rename(&swap_admin, &moved_orig).map_err(|e| e.to_string())?;
            fs::create_dir(&swap_admin).map_err(|e| e.to_string())?;
            fs::write(swap_admin.join("sentinel.txt"), b"keep-other\n").map_err(|e| e.to_string())
        };
        let err = add_detached_worktree_with_committer_and_config_with_hooks(
            &opened,
            &env,
            "det-swap",
            &swap_dest,
            tip,
            &committer,
            None,
            None,
            &WorktreeSetupHooks {
                after_admin_create_before_pin: Some(&swap_after_create),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            err.message.contains("identity changed"),
            "expected creation-to-first-pin mismatch, got: {}",
            err.message
        );
        let created_admin = err
            .created_admin
            .expect("staged publish proved ownership of original inode");
        let orig_id = FileIdentity::from_metadata(&fs::symlink_metadata(&moved_orig).unwrap());
        let repl_id = FileIdentity::from_metadata(&fs::symlink_metadata(&swap_admin).unwrap());
        assert_eq!(created_admin.admin_id, orig_id);
        assert_ne!(created_admin.admin_id, repl_id);
        assert_eq!(
            fs::read(swap_admin.join("sentinel.txt")).unwrap(),
            b"keep-other\n"
        );
        assert!(!swap_admin.join("commondir").exists());
        assert!(!swap_admin.join("HEAD").exists());
        assert!(!swap_dest.join(".git").exists());
    }

    #[test]
    fn detached_setup_fallback_mkdir_retains_uncertain_admin_on_swap_or_error() {
        use crate::discovery::{OpenHooks, open_fail_closed};
        use crate::safe_fs::publish_test_seam::{PublishTestHooks, install};
        use std::io;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        crate::test_git::run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("a.txt"), b"alpha\n").unwrap();
        crate::test_git::run_git(&repo_dir, &["add", "a.txt"]);
        crate::test_git::run_git(&repo_dir, &["commit", "-m", "init"]);
        let tip = gix::ObjectId::from_hex(
            crate::test_git::run_git(&repo_dir, &["rev-parse", "HEAD"])
                .trim()
                .as_bytes(),
        )
        .unwrap();

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let committer = ActorSignature {
            name: "Tester".to_string(),
            email: "tester@example.invalid".to_string(),
            unix_seconds: 1_700_000_000,
            offset_minutes: 0,
        };

        let _guard = install(PublishTestHooks {
            renameat_noreplace: Some(Box::new(|old_dir, old_name, new_dir, new_name| {
                // Simulate unsupported no-replace rename for directory publication while
                // keeping index publication working via `linkat` fallback.
                if new_name != c"index" {
                    return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
                }
                sys::renameat_noreplace(&old_dir, old_name, &new_dir, new_name)
            })),
            ..Default::default()
        });

        // 1. On fallback `mkdirat`, a post-create error MUST return `created_admin: None`
        //    because creation ownership is uncertain -> caller retains registration.
        let err_dest = tmp.path().join("fb-err");
        let fail_materialize = || Err("simulated failure".to_string());
        let err = add_detached_worktree_with_committer_and_config_with_hooks(
            &opened,
            &env,
            "fb-err",
            &err_dest,
            tip,
            &committer,
            None,
            None,
            &WorktreeSetupHooks {
                before_materialize: Some(&fail_materialize),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(err.message.contains("simulated failure"), "{}", err.message);
        assert!(
            err.created_admin.is_none(),
            "uncertain fallback creation ownership must not grant deletion authority"
        );

        // 2. Swapping `wt_admin` between fallback `mkdirat` and `openat_dir_nofollow` with
        //    a non-empty directory fails closed before writing admin files and returns
        //    `created_admin: None`.
        let swap_dest = tmp.path().join("fb-swap");
        let swap_admin = opened.common_dir.join("worktrees/fb-swap");
        let moved = tmp.path().join("fb-moved");
        let swap_nonempty = || {
            fs::rename(&swap_admin, &moved).map_err(|e| e.to_string())?;
            fs::create_dir(&swap_admin).map_err(|e| e.to_string())?;
            fs::write(swap_admin.join("sentinel.txt"), b"keep\n").map_err(|e| e.to_string())
        };
        let swap_err = add_detached_worktree_with_committer_and_config_with_hooks(
            &opened,
            &env,
            "fb-swap",
            &swap_dest,
            tip,
            &committer,
            None,
            None,
            &WorktreeSetupHooks {
                after_admin_create_before_pin: Some(&swap_nonempty),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            swap_err.message.contains("not empty"),
            "{}",
            swap_err.message
        );
        assert!(swap_err.created_admin.is_none());
        assert_eq!(
            fs::read(swap_admin.join("sentinel.txt")).unwrap(),
            b"keep\n"
        );
        assert!(!swap_admin.join("HEAD").exists());

        // 3. Clean fallback setup still succeeds and returns verified identities.
        let ok_dest = tmp.path().join("fb-ok");
        let created = add_detached_worktree_with_committer_and_config_with_hooks(
            &opened,
            &env,
            "fb-ok",
            &ok_dest,
            tip,
            &committer,
            None,
            None,
            &WorktreeSetupHooks::default(),
        )
        .unwrap();
        assert_eq!(created.work_dir, ok_dest);
        assert!(ok_dest.join("a.txt").is_file());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn attached_setup_rejects_creation_to_first_pin_dest_and_admin_swaps() {
        use crate::discovery::{OpenHooks, open_fail_closed};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        crate::test_git::run_git(&repo_dir, &["init", "-b", "main"]);
        fs::write(repo_dir.join("a.txt"), b"alpha\n").unwrap();
        crate::test_git::run_git(&repo_dir, &["add", "a.txt"]);
        crate::test_git::run_git(&repo_dir, &["commit", "-m", "init"]);
        crate::test_git::run_git(&repo_dir, &["branch", "b1"]);
        crate::test_git::run_git(&repo_dir, &["branch", "b2"]);

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        // 1. Destination swap right after creation fails closed before creating admin dir.
        let dest1 = tmp.path().join("att-dest-race");
        let moved1 = tmp.path().join("moved-att-dest-race");
        let swap_dest = || {
            fs::rename(&dest1, &moved1).map_err(|e| e.to_string())?;
            fs::create_dir(&dest1).map_err(|e| e.to_string())?;
            fs::write(dest1.join("sentinel.txt"), b"keep-dest\n").map_err(|e| e.to_string())
        };
        let err1 = add_attached_worktree_with_hooks(
            &opened,
            &env,
            "att-dest-race",
            &dest1,
            "refs/heads/b1",
            &WorktreeSetupHooks {
                after_dest_create_before_pin: Some(&swap_dest),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(err1.contains("identity changed"), "{err1}");
        assert_eq!(
            fs::read(dest1.join("sentinel.txt")).unwrap(),
            b"keep-dest\n"
        );
        assert!(!dest1.join(".git").exists());
        assert!(!opened.common_dir.join("worktrees/att-dest-race").exists());

        // 2. Admin swap right after creation fails closed before writing admin files.
        let dest2 = tmp.path().join("att-admin-race");
        let admin2 = opened.common_dir.join("worktrees/att-admin-race");
        let moved2 = tmp.path().join("moved-att-admin-race");
        let swap_admin = || {
            fs::rename(&admin2, &moved2).map_err(|e| e.to_string())?;
            fs::create_dir(&admin2).map_err(|e| e.to_string())?;
            fs::write(admin2.join("sentinel.txt"), b"keep-admin\n").map_err(|e| e.to_string())
        };
        let err2 = add_attached_worktree_with_hooks(
            &opened,
            &env,
            "att-admin-race",
            &dest2,
            "refs/heads/b2",
            &WorktreeSetupHooks {
                after_admin_create_before_pin: Some(&swap_admin),
                ..WorktreeSetupHooks::default()
            },
        )
        .unwrap_err();
        assert!(err2.contains("identity changed"), "{err2}");
        assert_eq!(
            fs::read(admin2.join("sentinel.txt")).unwrap(),
            b"keep-admin\n"
        );
        assert!(!admin2.join("HEAD").exists());
        assert!(!dest2.join(".git").exists());
    }
}
