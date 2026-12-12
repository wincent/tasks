use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use gix::attrs;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::filter::plumbing as gix_filter;
use gix::objs::tree::EntryKind;
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{
    ConfigRecord, ConfigScope, DiscoveryEnv, OpenedRepository, apply_effective_config,
    lexically_clean, parse_git_bool, prospective_worktree_config,
};
use crate::safe_fs::{
    MAX_COMMONDIR_BYTES, MAX_HEAD_BYTES, SafeFsError, ensure_worktree_empty_dir,
    read_bounded_regular_file, validate_worktree_rel_path, write_worktree_file,
    write_worktree_symlink,
};
use crate::state;
use crate::transactions::local_offset_minutes;

/// Linked worktree registration metadata, mirroring `git.Worktree` in Go.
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
    // so broken linked worktrees fail closed (matching Go `git_worktree_validate`).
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

    let objects = &repo.objects;
    for entry in index.entries() {
        let rela_path = entry.path(&index);
        validate_worktree_rel_path(rela_path.as_bytes())?;
        let mode = entry.mode;
        if mode != gix::index::entry::Mode::FILE && mode != gix::index::entry::Mode::FILE_EXECUTABLE
        {
            continue;
        }
        let platform = attr_stack
            .at_entry(rela_path, Some(EntryKind::Blob.into()), objects)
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
                    if let Ok(entry) = attr_stack.at_entry(p, Some(EntryKind::Blob.into()), objects)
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
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn add_detached_worktree_with_committer_and_config(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    destination: &Path,
    revision: gix::ObjectId,
    committer: &ActorSignature,
    config_override: Option<&[ConfigRecord]>,
    prepare_parent: Option<&mut dyn FnMut() -> Result<(), String>>,
) -> Result<PathBuf, String> {
    add_detached_worktree_inner(
        opened,
        env,
        name,
        destination,
        revision,
        committer,
        config_override,
        prepare_parent,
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
) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return Err("invalid worktree name".to_string());
    }
    committer.validate()?;

    let abs_dest = if destination.is_absolute() {
        lexically_clean(destination)
    } else {
        lexically_clean(
            &std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(destination),
        )
    };

    // 1. Validate revision is a commit and obtain its target tree.
    let commit = opened
        .repo
        .find_commit(revision)
        .map_err(|e| format!("lookup detached target commit: {e}"))?;
    let tree_id = commit
        .tree_id()
        .map_err(|e| format!("read target tree: {e}"))?
        .detach();

    // 2. Evaluate and FREEZE prospective configuration for detached worktree `name`,
    //    or use the caller-supplied destination config override.
    let frozen_config = match config_override {
        Some(records) => records.to_vec(),
        None => prospective_worktree_config(opened, env, name, None)?,
    };

    let eval_repo_owned;
    let eval_repo = match config_override {
        Some(_) => {
            let mut cloned = opened.repo.clone();
            apply_effective_config(&mut cloned, &frozen_config, env)?;
            eval_repo_owned = cloned;
            &eval_repo_owned
        }
        None => &opened.repo,
    };

    // 3. Preflight filters & encodings against target tree BEFORE any mutation!
    preflight_worktree_tree(eval_repo, &frozen_config, tree_id)?;

    // 4. Validate `<common_dir>/worktrees` and detect collisions BEFORE
    //    invoking `prepare_parent` or creating any directory.
    let worktrees_parent = opened.common_dir.join("worktrees");
    let worktrees_parent_present = validate_worktrees_parent_dir(&worktrees_parent)?;
    if fs::symlink_metadata(&abs_dest).is_ok() {
        return Err(format!(
            "worktree destination already exists: {}",
            abs_dest.display()
        ));
    }
    let wt_admin = worktrees_parent.join(name);
    if worktrees_parent_present && fs::symlink_metadata(&wt_admin).is_ok() {
        return Err(format!(
            "worktree registration already exists: {}",
            wt_admin.display()
        ));
    }

    // 5. Only now invoke prepare_parent (admission succeeded!).
    if let Some(prep) = prepare_parent {
        prep()?;
    }

    // 6. Exclusively create destination and admin directories (prevents races without deleting collisions).
    let worktrees_parent_existed = ensure_worktrees_parent_dir(&worktrees_parent)
        .map_err(|e| format!("detached worktree setup failed: {e}"))?;
    fs::create_dir(&abs_dest).map_err(|e| {
        format!(
            "worktree destination creation failed (retained {}): {e}",
            abs_dest.display()
        )
    })?;
    fs::create_dir(&wt_admin).map_err(|e| {
        format!(
            "detached worktree setup failed; inspect retained path {}: {e}",
            abs_dest.display()
        )
    })?;

    // 7. Write administrative files (`commondir`, `gitdir`, `HEAD`, `<dest>/.git`, reflog).
    let retain = |err: String| {
        format!(
            "detached worktree setup failed; inspect retained admin {} and path {}: {err}",
            wt_admin.display(),
            abs_dest.display()
        )
    };

    write_new_file(&wt_admin.join("commondir"), b"../..\n").map_err(retain)?;
    let dot_git = abs_dest.join(".git");
    write_new_file(&wt_admin.join("gitdir"), &format_path_line(b"", &dot_git)).map_err(retain)?;
    write_new_file(&dot_git, &format_path_line(b"gitdir: ", &wt_admin)).map_err(retain)?;
    write_new_file(&wt_admin.join("HEAD"), format!("{revision}\n").as_bytes()).map_err(retain)?;

    // Write HEAD reflog using the EXPLICIT admitted committer if logAllRefUpdates permits.
    let mut created_logs_dir = None;
    if log_all_ref_updates_enabled(&frozen_config) {
        let logs_dir = wt_admin.join("logs");
        fs::create_dir(&logs_dir).map_err(|e| retain(e.to_string()))?;
        let zero = opened.repo.object_hash().null();
        let line = format!(
            "{zero} {revision} {}\tdetach integration candidate\n",
            committer.format_reflog_actor()
        );
        write_new_file(&logs_dir.join("HEAD"), line.as_bytes()).map_err(retain)?;
        created_logs_dir = Some(logs_dir);
    }

    sync_worktree_admin_dirs(
        (!worktrees_parent_existed).then_some(opened.common_dir.as_path()),
        &worktrees_parent,
        &wt_admin,
        created_logs_dir.as_deref(),
        &abs_dest,
    )
    .map_err(retain)?;

    // 8. Materialize worktree and write index using the FROZEN prospective configuration!
    materialize_worktree_with_frozen_config(
        eval_repo,
        &wt_admin,
        &abs_dest,
        tree_id,
        &frozen_config,
    )
    .map_err(retain)?;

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
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return Err("invalid worktree name".to_string());
    }
    let abs_dest = if destination.is_absolute() {
        lexically_clean(destination)
    } else {
        lexically_clean(
            &std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(destination),
        )
    };
    let reference = opened
        .repo
        .find_reference(branch)
        .map_err(|e| format!("lookup worktree branch: {e}"))?;
    let commit_id = match reference.target() {
        gix::refs::TargetRef::Object(id) => id.to_owned(),
        gix::refs::TargetRef::Symbolic(_) => {
            return Err("worktree branch must not be symbolic".to_string());
        }
    };
    let tree_id = opened
        .repo
        .find_commit(commit_id)
        .map_err(|e| format!("lookup branch commit: {e}"))?
        .tree_id()
        .map_err(|e| format!("read branch tree: {e}"))?
        .detach();

    let frozen_config = prospective_worktree_config(opened, env, name, Some(branch))?;
    preflight_worktree_tree(&opened.repo, &frozen_config, tree_id)?;

    let worktrees_parent = opened.common_dir.join("worktrees");
    let worktrees_parent_present = validate_worktrees_parent_dir(&worktrees_parent)?;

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
    if worktrees_parent_present && fs::symlink_metadata(&wt_admin).is_ok() {
        return Err(format!(
            "worktree registration already exists: {}",
            wt_admin.display()
        ));
    }

    let worktrees_parent_existed = ensure_worktrees_parent_dir(&worktrees_parent)?;
    fs::create_dir(&abs_dest).map_err(|e| format!("create worktree dir: {e}"))?;
    fs::create_dir(&wt_admin).map_err(|e| format!("create worktree admin dir: {e}"))?;

    write_new_file(&wt_admin.join("commondir"), b"../..\n")?;
    let dot_git = abs_dest.join(".git");
    write_new_file(&wt_admin.join("gitdir"), &format_path_line(b"", &dot_git))?;
    write_new_file(&dot_git, &format_path_line(b"gitdir: ", &wt_admin))?;
    write_new_file(
        &wt_admin.join("HEAD"),
        format!("ref: {branch}\n").as_bytes(),
    )?;

    let mut created_logs_dir = None;
    if log_all_ref_updates_enabled(&frozen_config) {
        let logs_dir = wt_admin.join("logs");
        fs::create_dir(&logs_dir).map_err(|e| format!("create worktree logs dir: {e}"))?;
        let zero = opened.repo.object_hash().null();
        let actor = reflog_actor_from_records(&frozen_config);
        let short_branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let line = format!(
            "{zero} {commit_id} {}\tcheckout: moving from {short_branch} to {short_branch}\n",
            actor.format_reflog_actor()
        );
        write_new_file(&logs_dir.join("HEAD"), line.as_bytes())?;
        created_logs_dir = Some(logs_dir);
    }

    sync_worktree_admin_dirs(
        (!worktrees_parent_existed).then_some(opened.common_dir.as_path()),
        &worktrees_parent,
        &wt_admin,
        created_logs_dir.as_deref(),
        &abs_dest,
    )?;

    materialize_worktree_with_frozen_config(
        &opened.repo,
        &wt_admin,
        &abs_dest,
        tree_id,
        &frozen_config,
    )?;
    Ok(abs_dest)
}

fn materialize_worktree_with_frozen_config(
    source_repo: &gix::Repository,
    wt_admin: &Path,
    dest: &Path,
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

    // Apply per-worktree sparse patterns if enabled on the new worktree.
    let sparse_enabled = last_bool_config(frozen_config, "core.sparsecheckout").unwrap_or(false);
    if sparse_enabled {
        let sparse_path = wt_admin.join("info").join("sparse-checkout");
        match read_bounded_regular_file(&sparse_path, true, 8 << 20) {
            Ok((patterns, _)) => {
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
            Err(SafeFsError::NotFound) => {}
            Err(e) => return Err(format!("read sparse-checkout patterns: {e}")),
        }
    }

    let objects = &source_repo.objects;
    let should_interrupt = AtomicBool::new(false);
    let mut buf = Vec::new();
    let _ = &should_interrupt;

    // Materialize every non-SKIP_WORKTREE entry using our frozen filter pipeline
    // (guarantees the frozen config snapshot controls CRLF/encodings even if an
    // included file was overwritten after admission!).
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
            ensure_worktree_empty_dir(dest, rela_path.as_bytes(), false)?;
            continue;
        }
        let blob = source_repo
            .find_blob(id)
            .map_err(|e| format!("read blob '{}': {e}", rela_path))?;

        if mode == gix::index::entry::Mode::SYMLINK {
            if symlinks {
                write_worktree_symlink(dest, rela_path.as_bytes(), &blob.data, false)?;
            } else {
                let meta =
                    write_worktree_file(dest, rela_path.as_bytes(), &blob.data, false, None)?;
                index.entries_mut()[idx].stat = index_stat_from_metadata(&meta);
            }
        } else {
            buf.clear();
            let converted = pipeline
                .convert_to_worktree(
                    &blob.data,
                    rela_path.as_bstr(),
                    &mut |p: &BStr, out| {
                        if let Ok(e) = attr_stack.at_entry(p, Some(EntryKind::Blob.into()), objects)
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
            let meta = write_worktree_file(dest, rela_path.as_bytes(), &buf, false, perm)?;
            index.entries_mut()[idx].stat = index_stat_from_metadata(&meta);
        }
    }

    // Write the index file to `<wt_admin>/index`.
    let index_path = wt_admin.join("index");
    let mut index_file = gix::index::File::from_state(index.into(), index_path);
    index_file
        .write(Default::default(), Default::default())
        .map_err(|e| format!("write worktree index: {e}"))?;
    Ok(())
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

fn write_new_file(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    f.write_all(data)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    f.sync_all()
        .map_err(|e| format!("sync {}: {e}", path.display()))?;
    Ok(())
}

/// Check `<common_dir>/worktrees` without following symlinks or mutating disk.
/// Returns `Ok(true)` when it exists as a real directory, `Ok(false)` when it
/// does not exist yet, and an error when it is a symlink or non-directory.
fn validate_worktrees_parent_dir(worktrees_parent: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(worktrees_parent) {
        Ok(meta) if meta.file_type().is_dir() => Ok(true),
        Ok(_) => Err(format!(
            "worktrees directory {} is not a real directory",
            worktrees_parent.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!(
            "inspect worktrees directory {}: {e}",
            worktrees_parent.display()
        )),
    }
}

/// Ensure `<common_dir>/worktrees` is a real directory, creating it via
/// `fs::create_dir` (never following symlinks) when absent. Returns `Ok(true)`
/// when the directory already existed before this call and `Ok(false)` when it
/// was newly created (or raced into existence, so `<common_dir>` should be synced).
fn ensure_worktrees_parent_dir(worktrees_parent: &Path) -> Result<bool, String> {
    if validate_worktrees_parent_dir(worktrees_parent)? {
        return Ok(true);
    }
    match fs::create_dir(worktrees_parent) {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if validate_worktrees_parent_dir(worktrees_parent)? {
                Ok(false)
            } else {
                Err(format!(
                    "create worktrees directory {}: entry disappeared after AlreadyExists",
                    worktrees_parent.display()
                ))
            }
        }
        Err(e) => Err(format!(
            "create worktrees directory {}: {e}",
            worktrees_parent.display()
        )),
    }
}

fn sync_worktree_admin_dirs_with<F>(
    common_dir: Option<&Path>,
    worktrees_parent: &Path,
    wt_admin: &Path,
    logs_dir: Option<&Path>,
    abs_dest: &Path,
    mut sync_dir: F,
) -> Result<(), String>
where
    F: FnMut(&Path) -> Result<(), String>,
{
    sync_dir(abs_dest)?;
    if let Some(dest_parent) = abs_dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        sync_dir(dest_parent)?;
    }
    if let Some(logs) = logs_dir {
        sync_dir(logs)?;
    }
    sync_dir(wt_admin)?;
    sync_dir(worktrees_parent)?;
    if let Some(common) = common_dir {
        sync_dir(common)?;
    }
    Ok(())
}

fn sync_worktree_admin_dirs(
    common_dir: Option<&Path>,
    worktrees_parent: &Path,
    wt_admin: &Path,
    logs_dir: Option<&Path>,
    abs_dest: &Path,
) -> Result<(), String> {
    sync_worktree_admin_dirs_with(
        common_dir,
        worktrees_parent,
        wt_admin,
        logs_dir,
        abs_dest,
        state::sync_directory,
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
    fn write_new_file_and_sync_worktree_admin_dirs_enforce_durability_and_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let common_dir = tmp.path().join(".git");
        let worktrees_parent = common_dir.join("worktrees");
        let wt_admin = worktrees_parent.join("wt");
        let logs_dir = wt_admin.join("logs");
        let abs_dest = tmp.path().join("checkout");
        fs::create_dir_all(&logs_dir).unwrap();
        fs::create_dir(&abs_dest).unwrap();

        let head = wt_admin.join("HEAD");
        write_new_file(&head, b"ref: refs/heads/main\n").unwrap();
        assert_eq!(fs::read(&head).unwrap(), b"ref: refs/heads/main\n");
        assert!(write_new_file(&head, b"dup").is_err());

        sync_worktree_admin_dirs(
            Some(&common_dir),
            &worktrees_parent,
            &wt_admin,
            Some(&logs_dir),
            &abs_dest,
        )
        .unwrap();
        sync_worktree_admin_dirs(None, &worktrees_parent, &wt_admin, None, &abs_dest).unwrap();

        let missing_logs = wt_admin.join("missing-logs");
        let err = sync_worktree_admin_dirs(
            None,
            &worktrees_parent,
            &wt_admin,
            Some(&missing_logs),
            &abs_dest,
        )
        .unwrap_err();
        assert!(err.contains("open dir for sync"), "{err}");

        let missing_dest = tmp.path().join("missing-checkout");
        let missing_dest_err =
            sync_worktree_admin_dirs(None, &worktrees_parent, &wt_admin, None, &missing_dest)
                .unwrap_err();
        assert!(
            missing_dest_err.contains("open dir for sync"),
            "{missing_dest_err}"
        );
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
            Some(common_dir),
            worktrees_parent,
            wt_admin,
            Some(logs_dir),
            abs_dest,
            |dir| {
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
        sync_worktree_admin_dirs_with(None, worktrees_parent, wt_admin, None, abs_dest, |dir| {
            minimal.push(dir.to_path_buf());
            Ok(())
        })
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

        // Root or single-component paths without a non-empty parent omit dest_parent cleanly.
        for no_parent_dest in [Path::new("/"), Path::new("checkout")] {
            let mut order = Vec::new();
            sync_worktree_admin_dirs_with(
                None,
                worktrees_parent,
                wt_admin,
                None,
                no_parent_dest,
                |dir| {
                    order.push(dir.to_path_buf());
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                order,
                vec![
                    no_parent_dest.to_path_buf(),
                    wt_admin.to_path_buf(),
                    worktrees_parent.to_path_buf(),
                ]
            );
        }

        // Failure syncing `dest_parent` aborts before syncing `wt_admin`, `worktrees_parent`, or `common_dir`.
        let mut aborted = Vec::new();
        let err = sync_worktree_admin_dirs_with(
            Some(common_dir),
            worktrees_parent,
            wt_admin,
            Some(logs_dir),
            abs_dest,
            |dir| {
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
        let worktrees_parent = common_dir.join("worktrees");

        // 1. Absent -> validate returns Ok(false) without creating it; ensure creates real dir.
        assert!(!validate_worktrees_parent_dir(&worktrees_parent).unwrap());
        assert!(!worktrees_parent.exists());
        assert!(!ensure_worktrees_parent_dir(&worktrees_parent).unwrap());
        assert!(
            fs::symlink_metadata(&worktrees_parent)
                .unwrap()
                .file_type()
                .is_dir()
        );
        assert!(validate_worktrees_parent_dir(&worktrees_parent).unwrap());
        assert!(ensure_worktrees_parent_dir(&worktrees_parent).unwrap());
        fs::remove_dir(&worktrees_parent).unwrap();

        // 2. Symlink to existing outside directory -> rejected by both validate and ensure.
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, &worktrees_parent).unwrap();
        let err = validate_worktrees_parent_dir(&worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        let err = ensure_worktrees_parent_dir(&worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        assert!(fs::read_dir(&outside).unwrap().next().is_none());
        fs::remove_file(&worktrees_parent).unwrap();

        // 3. Dangling symlink -> rejected.
        symlink(tmp.path().join("missing-target"), &worktrees_parent).unwrap();
        let err = validate_worktrees_parent_dir(&worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        let err = ensure_worktrees_parent_dir(&worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        fs::remove_file(&worktrees_parent).unwrap();

        // 4. Regular file -> rejected.
        fs::write(&worktrees_parent, b"not-a-dir").unwrap();
        let err = validate_worktrees_parent_dir(&worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
        let err = ensure_worktrees_parent_dir(&worktrees_parent).unwrap_err();
        assert!(err.contains("not a real directory"), "{err}");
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
}
