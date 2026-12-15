use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gix::bstr::{BString, ByteSlice};
use gix::dir::walk::EmissionMode;
use gix::index::entry::Flags;
use gix::objs::{FindExt, TreeRefIter};
use gix::status::index_worktree::Item as IwItem;

use crate::discovery::{
    ConfigRecord, DiscoveryEnv, OpenHooks, OpenedRepository, lexically_clean,
    open_fail_closed_with_config_override, open_pinned_linked_worktree, parse_git_bool,
};
use crate::history::TreeEntry;
use crate::info_rules::{
    AttributesStack, AttributesStackSeed, build_attributes_stack_seed_with_workdir,
    build_attributes_stack_with_workdir, build_excludes_stack, build_excludes_stack_with_workdir,
    build_id_mapping_worktree_attributes_stack, build_status_excludes_resource_stack_with_workdir,
};
use crate::safe_fs::{
    FileIdentity, MAX_COMMONDIR_BYTES, OpenedDirAt, PinnedDirPath, SafeFsError,
    open_dir_nofollow_from_root, open_regular_file, preflight_worktree_dir_rules,
    preflight_worktree_path_ancestors, preflight_worktree_path_ancestors_from_fd,
    read_bounded_regular_file_at, remove_dir_all_at,
};
use crate::sys::{self, EntryKind, EntryStat};
use crate::transactions::{validate_index_format_bytes, validate_index_format_file};
use crate::worktrees::{
    CreatedWorktreeAdmin, VerifiedWorktreeIdentity, configured_external_filters, list_worktrees,
    safe_filter_options_from_records,
};

// ---------------------------------------------------------------------------
// Head, commits, exact-case references, and tree inspection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadInfo {
    pub branch: Option<String>,
    pub id: Option<gix::ObjectId>,
}

pub fn read_head(opened: &OpenedRepository) -> Result<HeadInfo, String> {
    let head = opened
        .repo
        .find_reference("HEAD")
        .map_err(|e| format!("read HEAD: {e}"))?;
    match head.target() {
        gix::refs::TargetRef::Object(oid) => {
            opened
                .repo
                .find_commit(oid)
                .map_err(|e| format!("resolve HEAD commit: {e}"))?;
            Ok(HeadInfo {
                branch: None,
                id: Some(oid.to_owned()),
            })
        }
        gix::refs::TargetRef::Symbolic(sym) => {
            let branch = sym.as_bstr().to_str_lossy().into_owned();
            if !branch.starts_with("refs/heads/") {
                return Err(format!("HEAD refers to a non-branch reference: {branch}"));
            }
            let Some(target) = opened
                .repo
                .try_find_reference(branch.as_str())
                .map_err(|e| format!("read HEAD target {branch}: {e}"))?
            else {
                return Ok(HeadInfo {
                    branch: Some(branch),
                    id: None,
                });
            };
            match target.target() {
                gix::refs::TargetRef::Symbolic(_) => {
                    Err(format!("HEAD branch is symbolic: {branch}"))
                }
                gix::refs::TargetRef::Object(oid) => {
                    opened
                        .repo
                        .find_commit(oid)
                        .map_err(|e| format!("resolve HEAD commit: {e}"))?;
                    Ok(HeadInfo {
                        branch: Some(branch),
                        id: Some(oid.to_owned()),
                    })
                }
            }
        }
    }
}

fn read_head_from_bytes(opened: &OpenedRepository, bytes: &[u8]) -> Result<HeadInfo, String> {
    if bytes.contains(&0) {
        return Err("read HEAD: HEAD contains NUL".to_string());
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|e| format!("read HEAD: {e}"))?
        .trim_end_matches([' ', '\t', '\r', '\n']);
    if text.is_empty() || text.contains('\n') || text.contains('\r') {
        return Err("read HEAD: malformed HEAD".to_string());
    }
    if let Some(rest) = text.strip_prefix("ref:") {
        let branch = rest.trim_start_matches([' ', '\t']).to_owned();
        if !branch.starts_with("refs/heads/") {
            return Err(format!("HEAD refers to a non-branch reference: {branch}"));
        }
        let Some(target) = opened
            .repo
            .try_find_reference(branch.as_str())
            .map_err(|e| format!("read HEAD target {branch}: {e}"))?
        else {
            return Ok(HeadInfo {
                branch: Some(branch),
                id: None,
            });
        };
        match target.target() {
            gix::refs::TargetRef::Symbolic(_) => Err(format!("HEAD branch is symbolic: {branch}")),
            gix::refs::TargetRef::Object(oid) => {
                opened
                    .repo
                    .find_commit(oid)
                    .map_err(|e| format!("resolve HEAD commit: {e}"))?;
                Ok(HeadInfo {
                    branch: Some(branch),
                    id: Some(oid.to_owned()),
                })
            }
        }
    } else {
        let oid =
            gix::ObjectId::from_hex(text.as_bytes()).map_err(|e| format!("read HEAD: {e}"))?;
        if oid.kind() != opened.repo.object_hash() {
            return Err("read HEAD: object hash kind mismatch".to_string());
        }
        opened
            .repo
            .find_commit(oid)
            .map_err(|e| format!("resolve HEAD commit: {e}"))?;
        Ok(HeadInfo {
            branch: None,
            id: Some(oid),
        })
    }
}

fn head_tree_id_from_head(
    opened: &OpenedRepository,
    head: &HeadInfo,
) -> Result<gix::ObjectId, String> {
    match head.id {
        Some(oid) => Ok(opened
            .repo
            .find_commit(oid)
            .map_err(|e| format!("resolve HEAD commit tree: {e}"))?
            .tree_id()
            .map_err(|e| format!("resolve HEAD commit tree: {e}"))?
            .detach()),
        None => Ok(gix::ObjectId::empty_tree(opened.repo.object_hash())),
    }
}

pub fn resolve_commit(opened: &OpenedRepository, rev: &str) -> Result<gix::ObjectId, String> {
    if rev.contains('\0') {
        return Err("revision contains NUL".to_string());
    }
    let spec = opened
        .repo
        .rev_parse_single(rev)
        .map_err(|e| format!("resolve commit {rev:?}: {e}"))?;
    peel_commit(opened, spec.detach())
}

pub fn peel_commit(opened: &OpenedRepository, id: gix::ObjectId) -> Result<gix::ObjectId, String> {
    let obj = opened
        .repo
        .find_object(id)
        .map_err(|e| format!("peel commit {id}: {e}"))?;
    let commit = obj
        .peel_to_commit()
        .map_err(|e| format!("peel commit {id}: {e}"))?;
    Ok(commit.id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefTarget {
    pub id: Option<gix::ObjectId>,
    pub symbolic: bool,
}

fn is_per_worktree_ref(name: &str) -> bool {
    !name.starts_with("refs/")
        || name.starts_with("refs/bisect/")
        || name.starts_with("refs/worktree/")
        || name.starts_with("refs/rewritten/")
}

/// Exact-case reference lookup returning `Ok(None)` when the reference does not
/// exist, and `Err` for casing mismatches, invalid reference names, and read
/// errors. Rejects case-folded APFS/HFS+ false matches (e.g. looking up
/// `refs/heads/Main` when only `refs/heads/main` exists on disk).
pub fn try_reference_exact(
    opened: &OpenedRepository,
    name: &str,
) -> Result<Option<RefTarget>, String> {
    let parts: Vec<&str> = name.split('/').collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return Err(format!("invalid reference name {name:?}"));
    }
    let Some(reference) = opened
        .repo
        .try_find_reference(name)
        .map_err(|e| format!("lookup reference {name:?}: {e}"))?
    else {
        return Ok(None);
    };
    let target = match reference.target() {
        gix::refs::TargetRef::Object(oid) => RefTarget {
            id: Some(oid.to_owned()),
            symbolic: false,
        },
        gix::refs::TargetRef::Symbolic(_) => RefTarget {
            id: None,
            symbolic: true,
        },
    };

    let per_wt = is_per_worktree_ref(name);
    let base_dir = if per_wt {
        &opened.git_dir
    } else {
        &opened.common_dir
    };
    let loose_path = base_dir.join(name);
    match fs::symlink_metadata(&loose_path) {
        Ok(meta) if !meta.is_dir() => {
            if !verify_exact_path_components(base_dir, &parts)? {
                return Err(format!("reference casing mismatch for {name:?}"));
            }
            return Ok(Some(target));
        }
        Ok(_) => return Err(format!("reference {name:?} is a directory")),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) => {}
        Err(e) => return Err(format!("inspect loose ref {name:?}: {e}")),
    }

    // No loose ref file: symbolic and per-worktree refs are never packed.
    if target.symbolic || per_wt {
        return Err(format!("reference {name:?} vanished or mismatched"));
    }

    // Verify exact byte match in packed-refs (gix compares packed-ref names byte-exact).
    let packed = opened
        .repo
        .refs
        .cached_packed_buffer()
        .map_err(|e| format!("read packed-refs: {e}"))?;
    let Some(packed) = packed else {
        return Err(format!("reference {name:?} missing from packed-refs"));
    };
    if packed
        .try_find(name)
        .map_err(|e| format!("lookup packed ref {name:?}: {e}"))?
        .is_none()
    {
        return Err(format!("reference casing mismatch for {name:?}"));
    }
    Ok(Some(target))
}

/// Exact-case reference lookup: rejects case-folded APFS/HFS+ false matches
/// (e.g. looking up `refs/heads/Main` when only `refs/heads/main` exists on disk).
pub fn reference_exact(opened: &OpenedRepository, name: &str) -> Result<RefTarget, String> {
    try_reference_exact(opened, name)?
        .ok_or_else(|| format!("lookup reference {name:?}: reference not found"))
}

/// Verify each path component exists with exact byte spelling in its parent directory.
pub(crate) fn verify_exact_path_components(base: &Path, parts: &[&str]) -> Result<bool, String> {
    let mut dir = base.to_path_buf();
    for &part in parts {
        let mut found = false;
        let rd = fs::read_dir(&dir).map_err(|e| format!("read dir {}: {e}", dir.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("read dir entry: {e}"))?;
            if entry.file_name().as_bytes() == part.as_bytes() {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
        dir.push(part);
    }
    Ok(true)
}

pub fn references_with_prefix(
    opened: &OpenedRepository,
    prefix: &str,
) -> Result<BTreeMap<String, RefTarget>, String> {
    let platform = opened
        .repo
        .references()
        .map_err(|e| format!("list references: {e}"))?;
    let iter = platform
        .prefixed(prefix)
        .map_err(|e| format!("list references with prefix {prefix:?}: {e}"))?;
    let mut out = BTreeMap::new();
    for item in iter {
        let reference = item.map_err(|e| format!("iterate reference: {e}"))?;
        let name = reference.name().as_bstr().to_str_lossy().into_owned();
        let target = match reference.target() {
            gix::refs::TargetRef::Object(oid) => RefTarget {
                id: Some(oid.to_owned()),
                symbolic: false,
            },
            gix::refs::TargetRef::Symbolic(_) => RefTarget {
                id: None,
                symbolic: true,
            },
        };
        out.insert(name, target);
    }
    Ok(out)
}

pub fn validate_literal_path(path: &str) -> Result<(), String> {
    if path.is_empty()
        || path.contains('\0')
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains("//")
    {
        return Err(format!("invalid literal repository path: {path:?}"));
    }
    for comp in path.split('/') {
        if comp.is_empty()
            || comp == "."
            || comp == ".."
            || comp.as_bytes().eq_ignore_ascii_case(b".git")
        {
            return Err(format!("invalid literal repository path: {path:?}"));
        }
    }
    Ok(())
}

pub fn tree_at(
    opened: &OpenedRepository,
    revision: gix::ObjectId,
    dir_path: Option<&str>,
) -> Result<Vec<TreeEntry>, String> {
    match tree_at_optional(opened, revision, dir_path)? {
        Some(entries) => Ok(entries),
        None => Err(format!("tree path not found: {:?}", dir_path.unwrap_or(""))),
    }
}

/// Read immediate entries of the root tree (`dir_path == None`) or a literal
/// directory path (`dir_path == Some(p)`) in `revision`.
/// Returns `Ok(None)` when `dir_path` does not exist in `revision`, `Err` when
/// an intermediate or final path component is not a tree (directory), and
/// preserves non-UTF-8 entry filenames as lossy strings with `invalid_utf8: true`.
pub fn tree_at_optional(
    opened: &OpenedRepository,
    revision: gix::ObjectId,
    dir_path: Option<&str>,
) -> Result<Option<Vec<TreeEntry>>, String> {
    let mut tree_id = opened
        .repo
        .find_commit(revision)
        .map_err(|e| format!("read commit {revision}: {e}"))?
        .tree_id()
        .map_err(|e| format!("read commit tree: {e}"))?
        .detach();
    let hash_kind = opened.repo.object_hash();
    if let Some(p) = dir_path {
        validate_literal_path(p)?;
        let parts: Vec<&str> = p.split('/').collect();
        let mut walked = String::new();
        for (idx, &part) in parts.iter().enumerate() {
            let is_last = idx + 1 == parts.len();
            if !walked.is_empty() {
                walked.push('/');
            }
            walked.push_str(part);
            let obj = opened
                .repo
                .find_object(tree_id)
                .map_err(|e| format!("read tree {tree_id}: {e}"))?;
            let mut next = None;
            for e in TreeRefIter::from_bytes(&obj.data, hash_kind) {
                let e = e.map_err(|err| format!("parse tree: {err}"))?;
                if e.filename == part.as_bytes().as_bstr() {
                    if !e.mode.is_tree() {
                        if !is_last && walked == "archive" {
                            return Err(format!(
                                "archive directory is obstructed in tasks: {walked}"
                            ));
                        }
                        return Err(format!(
                            "expected a directory in the committed tree: {walked:?}"
                        ));
                    }
                    next = Some(e.oid.to_owned());
                    break;
                }
            }
            match next {
                Some(id) => tree_id = id,
                None => return Ok(None),
            }
        }
    }
    let obj = opened
        .repo
        .find_object(tree_id)
        .map_err(|e| format!("read tree {tree_id}: {e}"))?;
    let mut out = Vec::new();
    for e in TreeRefIter::from_bytes(&obj.data, hash_kind) {
        let e = e.map_err(|err| format!("parse tree: {err}"))?;
        let (name, invalid_utf8) = match std::str::from_utf8(e.filename.as_bytes()) {
            Ok(s) => (s.to_owned(), false),
            Err(_) => (e.filename.to_str_lossy().into_owned(), true),
        };
        out.push(TreeEntry {
            name,
            id: e.oid.to_owned(),
            mode: e.mode.value() as u32,
            invalid_utf8,
        });
    }
    Ok(Some(out))
}

// ---------------------------------------------------------------------------
// Worktree status, fail-closed unreadable directory checks, & IndexAudit
// ---------------------------------------------------------------------------

pub const STATUS_INDEX_NEW: u32 = 1 << 0;
pub const STATUS_INDEX_MODIFIED: u32 = 1 << 1;
pub const STATUS_INDEX_DELETED: u32 = 1 << 2;
pub const STATUS_INDEX_TYPECHANGE: u32 = 1 << 3;
pub const STATUS_WT_NEW: u32 = 1 << 7;
pub const STATUS_WT_MODIFIED: u32 = 1 << 8;
pub const STATUS_WT_DELETED: u32 = 1 << 9;
pub const STATUS_WT_TYPECHANGE: u32 = 1 << 10;
pub const STATUS_WT_UNREADABLE: u32 = 1 << 12;
pub const STATUS_IGNORED: u32 = 1 << 14;
pub const STATUS_CONFLICTED: u32 = 1 << 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusChange {
    pub path: String,
    pub status: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexAudit {
    pub has_assume_valid: bool,
    pub assume_valid_path: Option<String>,
    pub has_skip_worktree: bool,
    pub has_intent_to_add: bool,
    pub has_gitlink: bool,
    pub has_conflicts: bool,
}

pub fn describe_changes(changes: &[StatusChange]) -> String {
    let groups: &[(&str, u32)] = &[
        ("conflicted", STATUS_CONFLICTED),
        (
            "staged",
            STATUS_INDEX_NEW
                | STATUS_INDEX_MODIFIED
                | STATUS_INDEX_DELETED
                | STATUS_INDEX_TYPECHANGE,
        ),
        (
            "unstaged",
            STATUS_WT_MODIFIED | STATUS_WT_DELETED | STATUS_WT_TYPECHANGE,
        ),
        ("untracked", STATUS_WT_NEW),
        ("unreadable", STATUS_WT_UNREADABLE),
        ("ignored", STATUS_IGNORED),
    ];
    let mut parts = Vec::new();
    for &(name, mask) in groups {
        let mut count = 0usize;
        let mut samples = Vec::new();
        for ch in changes {
            if ch.status & mask != 0 {
                count += 1;
                if samples.len() < 3 {
                    samples.push(format!("{:?}", ch.path));
                }
            }
        }
        if count > 0 {
            if count > samples.len() {
                samples.push(format!("and {} more", count - samples.len()));
            }
            parts.push(format!("{count} {name} ({})", samples.join(", ")));
        }
    }
    if parts.is_empty() && !changes.is_empty() {
        return format!("{} changes with unknown status", changes.len());
    }
    parts.join("; ")
}

fn effective_ignore_case(opened: &OpenedRepository) -> Result<bool, String> {
    match opened
        .effective_records
        .iter()
        .rev()
        .find(|rec| rec.key == "core.ignorecase")
    {
        Some(rec) => {
            parse_git_bool(rec.value.as_deref()).map_err(|e| format!("core.ignorecase: {e}"))
        }
        None => Ok(false),
    }
}

fn collect_tracked_dirs(
    index: &gix::index::State,
    ignore_case: bool,
) -> (HashSet<PathBuf>, HashSet<Vec<u8>>) {
    let mut tracked_dirs: HashSet<PathBuf> = HashSet::new();
    let mut tracked_dirs_ci: HashSet<Vec<u8>> = HashSet::new();
    for entry in index.entries() {
        let p = entry.path(index);
        if let Ok(rel) = gix::path::from_bstr(p) {
            let mut cur = rel.parent();
            while let Some(parent) = cur {
                if parent.as_os_str().is_empty() {
                    break;
                }
                if !tracked_dirs.insert(parent.to_path_buf()) {
                    break;
                }
                if ignore_case {
                    tracked_dirs_ci.insert(parent.as_os_str().as_bytes().to_ascii_lowercase());
                }
                cur = parent.parent();
            }
        }
    }
    (tracked_dirs, tracked_dirs_ci)
}

/// Fail-closed check that every relevant directory in the worktree is readable
/// and traversable (never silently skipping `chmod 000` directories like `gix-dir`
/// status can do). Ignored untracked directories are skipped unless
/// `include_ignored` is true; tracked directories are NEVER skipped.
pub fn check_readable_directories(
    opened: &OpenedRepository,
    index: &gix::index::State,
    include_ignored: bool,
) -> Result<(), String> {
    let workdir = opened
        .work_dir
        .as_deref()
        .ok_or_else(|| "inspect worktree directories: bare repository".to_string())?;
    let root_fd = open_dir_checked(workdir, false)?;
    check_readable_directories_from_fd(opened, &root_fd, workdir, workdir, index, include_ignored)
}

fn check_readable_directories_from_fd(
    opened: &OpenedRepository,
    root_fd: &impl AsFd,
    io_workdir: &Path,
    display_workdir: &Path,
    index: &gix::index::State,
    include_ignored: bool,
) -> Result<(), String> {
    verify_dir_traversable(root_fd, display_workdir)?;
    let ignore_case = effective_ignore_case(opened)?;
    let (tracked_dirs, tracked_dirs_ci) = if include_ignored {
        (HashSet::new(), HashSet::new())
    } else {
        collect_tracked_dirs(index, ignore_case)
    };
    let mut excludes = build_excludes_stack_with_workdir(
        &opened.repo,
        &opened.info_rules,
        index,
        None,
        gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
        io_workdir,
    )
    .map_err(|e| format!("load ignore rules: {e}"))?;

    let mut visited = HashSet::new();
    let mut walk = ReadableDirWalk {
        root: display_workdir,
        tracked_dirs: &tracked_dirs,
        tracked_dirs_ci: &tracked_dirs_ci,
        excludes: &mut excludes,
        objects: &opened.repo.objects,
        include_ignored,
        visited: &mut visited,
    };
    walk.visit(Path::new(""), root_fd)
}

#[derive(Default)]
struct CaseFoldedPathTrie {
    is_target: bool,
    children: HashMap<Vec<u8>, CaseFoldedPathTrie>,
}

impl CaseFoldedPathTrie {
    fn insert(&mut self, path: &str) {
        let mut node = self;
        for comp in path.split('/') {
            let key = comp.as_bytes().to_ascii_lowercase();
            node = node.children.entry(key).or_default();
        }
        node.is_target = true;
    }
}

fn check_case_folded_child<F: gix::objs::Find>(
    workdir: &Path,
    parent_fd: &OwnedFd,
    c_name: &CStr,
    child_rel: &Path,
    child_full: &Path,
    child_node: &CaseFoldedPathTrie,
    walk: &mut ReadableDirWalk<'_, F>,
) -> Result<(), String> {
    let Some(kind) = sys::fstatat_nofollow(parent_fd, c_name).map_err(|e| {
        format!(
            "inspect worktree directories: {}: {e}",
            child_full.display()
        )
    })?
    else {
        return Ok(());
    };
    if kind != EntryKind::Dir {
        return Ok(());
    }
    if walk.is_excluded(child_rel)? {
        return Ok(());
    }
    let child_fd = openat_dir_checked(parent_fd, c_name, child_full)?;
    preflight_worktree_dir_rules(&child_fd, child_full)?;
    walk_case_folded_path_trie(workdir, child_rel, &child_fd, child_node, walk)
}

fn walk_case_folded_path_trie<F: gix::objs::Find>(
    workdir: &Path,
    rel: &Path,
    dir_fd: &OwnedFd,
    node: &CaseFoldedPathTrie,
    walk: &mut ReadableDirWalk<'_, F>,
) -> Result<(), String> {
    if node.is_target {
        return walk.visit(rel, dir_fd);
    }
    if node.children.is_empty() {
        return Ok(());
    }

    let has_ascii_alpha = node
        .children
        .keys()
        .any(|key| key.iter().any(u8::is_ascii_alphabetic));
    if !has_ascii_alpha {
        let mut keys: Vec<&[u8]> = node.children.keys().map(Vec::as_slice).collect();
        keys.sort_unstable();
        for key in keys {
            let child_node = &node.children[key];
            let name_os = OsStr::from_bytes(key);
            let child_rel = if rel.as_os_str().is_empty() {
                PathBuf::from(name_os)
            } else {
                rel.join(name_os)
            };
            let child_full = workdir.join(&child_rel);
            let c_name = CString::new(key).map_err(|e| {
                format!(
                    "inspect worktree directories: {}: {e}",
                    child_full.display()
                )
            })?;
            check_case_folded_child(
                workdir,
                dir_fd,
                &c_name,
                &child_rel,
                &child_full,
                child_node,
                walk,
            )?;
        }
        return Ok(());
    }

    let full = if rel.as_os_str().is_empty() {
        workdir.to_path_buf()
    } else {
        workdir.join(rel)
    };
    let mut names = sys::read_dir_entry_names(dir_fd)
        .map_err(|e| format!("inspect worktree directories: {}: {e}", full.display()))?;
    names.sort();
    for c_name in names {
        let bytes = c_name.as_bytes();
        if bytes.eq_ignore_ascii_case(b".git") {
            continue;
        }
        let lower = bytes.to_ascii_lowercase();
        let Some(child_node) = node.children.get(&lower) else {
            continue;
        };
        let name_os = OsStr::from_bytes(bytes);
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(name_os)
        } else {
            rel.join(name_os)
        };
        let child_full = workdir.join(&child_rel);
        check_case_folded_child(
            workdir,
            dir_fd,
            &c_name,
            &child_rel,
            &child_full,
            child_node,
            walk,
        )?;
    }

    Ok(())
}

/// Fail-closed readability check scoped to `literal_paths`: validates the worktree
/// root, every existing ancestor directory of each requested literal path, and the
/// subtree under any requested literal path that is itself a directory. When
/// `ignore_case` is true (matching `core.ignorecase`), ASCII case-variant real
/// directories are also discovered and preflighted. Unrelated directories outside
/// `literal_paths` are not touched. Ignored untracked directories are skipped only
/// when `include_ignored` is false and nothing under them is tracked.
pub fn check_readable_path_directories(
    opened: &OpenedRepository,
    index: &gix::index::State,
    literal_paths: &[&str],
    include_ignored: bool,
    ignore_case: bool,
) -> Result<(), String> {
    let workdir = opened
        .work_dir
        .as_deref()
        .ok_or_else(|| "inspect worktree directories: bare repository".to_string())?;
    let root_fd = open_dir_checked(workdir, false)?;
    preflight_worktree_dir_rules(&root_fd, workdir)?;

    let (tracked_dirs, tracked_dirs_ci) = if include_ignored {
        (HashSet::new(), HashSet::new())
    } else {
        collect_tracked_dirs(index, ignore_case)
    };
    let mut excludes = build_excludes_stack(
        &opened.repo,
        &opened.info_rules,
        index,
        None,
        gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
    )
    .map_err(|e| format!("load ignore rules: {e}"))?;

    let mut visited_subtrees: HashSet<PathBuf> = HashSet::new();
    let mut walk = ReadableDirWalk {
        root: workdir,
        tracked_dirs: &tracked_dirs,
        tracked_dirs_ci: &tracked_dirs_ci,
        excludes: &mut excludes,
        objects: &opened.repo.objects,
        include_ignored,
        visited: &mut visited_subtrees,
    };

    if ignore_case {
        let mut trie = CaseFoldedPathTrie::default();
        for &p in literal_paths {
            validate_literal_path(p)?;
            trie.insert(p);
        }
        return walk_case_folded_path_trie(workdir, Path::new(""), &root_fd, &trie, &mut walk);
    }

    // Reuse the currently open verified ancestor FD chain across consecutive
    // paths with shared prefixes (bounded by directory depth), and remember
    // missing/non-directory/ignored prefixes without re-statting them.
    let mut active_ancestors: Vec<(&str, OwnedFd)> = Vec::new();
    let mut skipped_dirs: HashSet<PathBuf> = HashSet::new();

    'next_path: for &p in literal_paths {
        validate_literal_path(p)?;
        let parts: Vec<&str> = p.split('/').collect();
        let shared = active_ancestors
            .iter()
            .zip(parts.iter())
            .take_while(|((open_comp, _), part)| open_comp == *part)
            .count();
        active_ancestors.truncate(shared);

        let mut cur_rel = PathBuf::new();
        for &comp in &parts[..shared] {
            cur_rel.push(comp);
        }

        for &comp in &parts[shared..] {
            cur_rel.push(comp);
            if skipped_dirs.contains(&cur_rel) {
                continue 'next_path;
            }
            let cur_full = workdir.join(&cur_rel);
            let c_comp = CString::new(comp.as_bytes()).map_err(|e| {
                format!("inspect worktree directories: {}: {e}", cur_full.display())
            })?;
            let parent_fd = active_ancestors
                .last()
                .map_or(root_fd.as_fd(), |(_, fd)| fd.as_fd());
            let kind = sys::fstatat_nofollow(&parent_fd, &c_comp).map_err(|e| {
                format!("inspect worktree directories: {}: {e}", cur_full.display())
            })?;
            if kind != Some(EntryKind::Dir) {
                skipped_dirs.insert(cur_rel);
                continue 'next_path;
            }
            if walk.is_excluded(&cur_rel)? {
                skipped_dirs.insert(cur_rel);
                continue 'next_path;
            }
            let dir_fd = openat_dir_checked(&parent_fd, &c_comp, &cur_full)?;
            preflight_worktree_dir_rules(&dir_fd, &cur_full)?;
            active_ancestors.push((comp, dir_fd));
        }

        if let Some((_, target_fd)) = active_ancestors.last() {
            walk.visit(&cur_rel, target_fd)?;
        }
    }

    Ok(())
}

fn verify_dir_traversable(dir_fd: &impl AsFd, display_path: &Path) -> Result<(), String> {
    // Check execute (+x) permission directly on the opened directory descriptor
    // by statting `.` relative to `dir_fd`, avoiding any path-based TOCTOU.
    match sys::fstatat_nofollow(dir_fd, c".") {
        Ok(Some(EntryKind::Dir)) => Ok(()),
        Ok(Some(_)) => Err(format!(
            "inspect worktree directories: {}: not a directory",
            display_path.display()
        )),
        Ok(None) => Err(format!(
            "inspect worktree directories: {}: {}",
            display_path.display(),
            io::Error::from(io::ErrorKind::NotFound)
        )),
        Err(e) => Err(format!(
            "inspect worktree directories: {}: {e}",
            display_path.display()
        )),
    }
}

fn open_dir_checked(path: &Path, no_follow: bool) -> Result<OwnedFd, String> {
    let mut flags = libc::O_DIRECTORY | libc::O_NONBLOCK;
    if no_follow {
        flags |= libc::O_NOFOLLOW;
    }
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|err| format!("inspect worktree directories: {}: {err}", path.display()))?;
    let dir_fd = OwnedFd::from(dir);
    verify_dir_traversable(&dir_fd, path)?;
    Ok(dir_fd)
}

fn openat_dir_checked(
    parent_fd: &impl AsFd,
    name: &CStr,
    display_path: &Path,
) -> Result<OwnedFd, String> {
    let dir_fd = sys::openat_dir_nofollow(parent_fd, name).map_err(|err| {
        format!(
            "inspect worktree directories: {}: {err}",
            display_path.display()
        )
    })?;
    verify_dir_traversable(&dir_fd, display_path)?;
    Ok(dir_fd)
}

struct ReadableDirWalk<'a, F> {
    root: &'a Path,
    tracked_dirs: &'a HashSet<PathBuf>,
    tracked_dirs_ci: &'a HashSet<Vec<u8>>,
    excludes: &'a mut gix::worktree::Stack,
    objects: &'a F,
    include_ignored: bool,
    visited: &'a mut HashSet<PathBuf>,
}

impl<F: gix::objs::Find> ReadableDirWalk<'_, F> {
    fn is_excluded(&mut self, rel: &Path) -> Result<bool, String> {
        if self.include_ignored
            || self.tracked_dirs.contains(rel)
            || (!self.tracked_dirs_ci.is_empty()
                && self
                    .tracked_dirs_ci
                    .contains(&rel.as_os_str().as_bytes().to_ascii_lowercase()))
        {
            return Ok(false);
        }
        let bpath = gix::path::os_str_into_bstr(rel.as_os_str())
            .map_err(|e| format!("inspect worktree directories: {e}"))?;
        let platform = self
            .excludes
            .at_path(bpath, Some(gix::index::entry::Mode::DIR), self.objects)
            .map_err(|e| format!("check directory ignore rules: {e}"))?;
        Ok(platform.is_excluded())
    }

    fn visit(&mut self, rel: &Path, dir_fd: &impl AsFd) -> Result<(), String> {
        if !self.visited.insert(rel.to_path_buf()) {
            return Ok(());
        }
        let full = if rel.as_os_str().is_empty() {
            self.root.to_path_buf()
        } else {
            self.root.join(rel)
        };
        preflight_worktree_dir_rules(dir_fd, &full)?;
        let names = sys::read_dir_entry_names(dir_fd)
            .map_err(|e| format!("inspect worktree directories: {}: {e}", full.display()))?;
        for c_name in names {
            if c_name.as_bytes().eq_ignore_ascii_case(b".git") {
                continue;
            }
            let name_os = OsStr::from_bytes(c_name.as_bytes());
            let child_rel = if rel.as_os_str().is_empty() {
                PathBuf::from(name_os)
            } else {
                rel.join(name_os)
            };
            if self.visited.contains(&child_rel) {
                continue;
            }
            let child_full = self.root.join(&child_rel);
            let Some(kind) = sys::fstatat_nofollow(dir_fd, &c_name).map_err(|e| {
                format!(
                    "inspect worktree directories: {}: {e}",
                    child_full.display()
                )
            })?
            else {
                continue;
            };
            if kind != EntryKind::Dir {
                continue;
            }
            if self.is_excluded(&child_rel)? {
                continue;
            }
            let child_fd = openat_dir_checked(dir_fd, &c_name, &child_full)?;
            self.visit(&child_rel, &child_fd)?;
        }
        Ok(())
    }
}

const BROAD_PATHSPEC_THRESHOLD: usize = 32;

struct LiteralPathMatcher<'a> {
    exact: HashSet<&'a str>,
}

impl<'a> LiteralPathMatcher<'a> {
    fn new(paths: &'a [&'a str]) -> Self {
        Self {
            exact: paths.iter().copied().collect(),
        }
    }

    fn has_strict_ancestor(&self, path: &str) -> bool {
        let bytes = path.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'/' && self.exact.contains(&path[..i]) {
                return true;
            }
        }
        false
    }

    fn matches(&self, path: &str) -> bool {
        self.exact.contains(path) || self.has_strict_ancestor(path)
    }
}

fn collect_ancestor_dirs<'a>(
    paths: &[&'a str],
    ignore_case: bool,
) -> (HashSet<&'a str>, HashSet<Vec<u8>>) {
    let mut exact = HashSet::new();
    let mut ci = HashSet::new();
    for &p in paths {
        let bytes = p.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'/' {
                let anc = &p[..i];
                if exact.insert(anc) && ignore_case {
                    ci.insert(anc.as_bytes().to_ascii_lowercase());
                }
            }
        }
    }
    (exact, ci)
}

fn unreferenced_top_level_dir_excludes(
    workdir: &Path,
    paths: &[&str],
    ignore_case: bool,
) -> Result<Vec<BString>, String> {
    let mut referenced_top: HashSet<&[u8]> = HashSet::new();
    let mut referenced_top_ci: HashSet<Vec<u8>> = HashSet::new();
    for &p in paths {
        let top = p.split('/').next().unwrap_or(p).as_bytes();
        if referenced_top.insert(top) && ignore_case {
            referenced_top_ci.insert(top.to_ascii_lowercase());
        }
    }

    let root_fd = open_dir_checked(workdir, false)?;
    let mut names = sys::read_dir_entry_names(&root_fd)
        .map_err(|e| format!("inspect worktree directories: {}: {e}", workdir.display()))?;
    names.sort();

    let mut excludes = Vec::new();
    for c_name in names {
        let bytes = c_name.as_bytes();
        if bytes.eq_ignore_ascii_case(b".git") {
            continue;
        }
        let is_referenced = referenced_top.contains(bytes)
            || (ignore_case && referenced_top_ci.contains(&bytes.to_ascii_lowercase()));
        if is_referenced {
            continue;
        }
        let Some(kind) = sys::fstatat_nofollow(&root_fd, &c_name).map_err(|e| {
            let full = workdir.join(OsStr::from_bytes(bytes));
            format!("inspect worktree directories: {}: {e}", full.display())
        })?
        else {
            continue;
        };
        if kind == EntryKind::Dir {
            let mut pat = BString::from(":(top,exclude,literal)");
            pat.extend_from_slice(bytes);
            excludes.push(pat);
        }
    }
    Ok(excludes)
}

/// Build an O(1)-sized `gix` pathspec list for large `literal_paths` sets so
/// `gix-pathspec::Search` avoids O(N^2) linear pattern scanning across all entries.
fn build_broad_pathspecs(
    workdir: &Path,
    paths: &[&str],
    ignore_case: bool,
) -> Result<Vec<BString>, String> {
    let has_root_path = paths.iter().any(|p| !p.contains('/'));
    if !has_root_path {
        let mut parents: Vec<&str> = paths
            .iter()
            .filter_map(|p| p.rsplit_once('/').map(|(parent, _)| parent))
            .collect();
        parents.sort_unstable();
        parents.dedup();
        let parent_matcher = LiteralPathMatcher::new(&parents);
        let minimal: Vec<&str> = parents
            .iter()
            .copied()
            .filter(|d| !parent_matcher.has_strict_ancestor(d))
            .collect();
        if minimal.len() <= BROAD_PATHSPEC_THRESHOLD {
            return Ok(minimal
                .into_iter()
                .map(|d| BString::from(format!(":(top,literal){d}")))
                .collect());
        }

        let mut top_dirs: Vec<&str> = minimal
            .iter()
            .map(|d| d.split('/').next().unwrap_or(d))
            .collect();
        top_dirs.sort_unstable();
        top_dirs.dedup();
        if top_dirs.len() <= BROAD_PATHSPEC_THRESHOLD {
            return Ok(top_dirs
                .into_iter()
                .map(|d| BString::from(format!(":(top,literal){d}")))
                .collect());
        }
    }

    let excludes = unreferenced_top_level_dir_excludes(workdir, paths, ignore_case)?;
    if excludes.len() <= BROAD_PATHSPEC_THRESHOLD {
        Ok(excludes)
    } else {
        Ok(Vec::new())
    }
}

struct ScopedDirwalkDelegate<'a> {
    matcher: &'a LiteralPathMatcher<'a>,
    ancestor_dirs: &'a HashSet<&'a str>,
    ancestor_dirs_ci: &'a HashSet<Vec<u8>>,
    ignore_case: bool,
    include_ignored: bool,
    entries: Vec<gix::dir::Entry>,
}

impl gix::dir::walk::Delegate for ScopedDirwalkDelegate<'_> {
    fn emit(
        &mut self,
        entry: gix::dir::EntryRef<'_>,
        _collapsed_directory_status: Option<gix::dir::entry::Status>,
    ) -> gix::dir::walk::Action {
        if entry.disk_kind != Some(gix::dir::entry::Kind::Untrackable) {
            let path = entry.rela_path.to_str_lossy();
            if self.matcher.matches(path.as_ref()) {
                self.entries.push(entry.to_owned());
            }
        }
        std::ops::ControlFlow::Continue(())
    }

    fn can_recurse(
        &mut self,
        entry: gix::dir::EntryRef<'_>,
        for_deletion: Option<gix::dir::walk::ForDeletionMode>,
        worktree_root_is_repository: bool,
    ) -> bool {
        if entry.rela_path.is_empty() {
            return entry.status.can_recurse(
                entry.disk_kind,
                entry.pathspec_match,
                for_deletion,
                worktree_root_is_repository,
            );
        }
        if entry.pathspec_match == Some(gix::dir::entry::PathspecMatch::Excluded) {
            return false;
        }
        let is_recursable = entry.disk_kind.is_some_and(|ft| {
            if worktree_root_is_repository {
                ft.is_dir()
            } else {
                ft == gix::dir::entry::Kind::Directory
            }
        });
        if !is_recursable {
            return false;
        }
        let path = entry.rela_path.to_str_lossy();
        let in_scope = self.matcher.matches(path.as_ref())
            || self.ancestor_dirs.contains(path.as_ref())
            || (self.ignore_case
                && !self.ancestor_dirs_ci.is_empty()
                && self
                    .ancestor_dirs_ci
                    .contains(&entry.rela_path.as_bytes().to_ascii_lowercase()));
        if !in_scope {
            return false;
        }
        match entry.status {
            gix::dir::entry::Status::Pruned => false,
            gix::dir::entry::Status::Ignored(_) => self.include_ignored,
            gix::dir::entry::Status::Untracked | gix::dir::entry::Status::Tracked => true,
        }
    }
}

fn record_dirwalk_entry(
    entry: &gix::dir::Entry,
    workdir: &Path,
    include_ignored: bool,
    matcher: Option<&LiteralPathMatcher<'_>>,
    by_path: &mut BTreeMap<String, u32>,
) {
    use gix::dir::entry::Status as DirStatus;
    let mut bit = match entry.status {
        DirStatus::Untracked => STATUS_WT_NEW,
        DirStatus::Ignored(_) => {
            if include_ignored {
                STATUS_IGNORED
            } else {
                0
            }
        }
        DirStatus::Tracked | DirStatus::Pruned => 0,
    };
    if bit == 0 {
        return;
    }
    let rela_lossy = entry.rela_path.to_str_lossy();
    let mut is_dir = matches!(
        entry.disk_kind,
        Some(gix::dir::entry::Kind::Directory | gix::dir::entry::Kind::Repository)
    );
    if let Ok(rel) = gix::path::from_bstr(entry.rela_path.as_bstr()) {
        let full = workdir.join(rel.as_ref());
        if !is_dir && entry.disk_kind.is_none() {
            if let Ok(meta) = fs::symlink_metadata(&full) {
                is_dir = meta.file_type().is_dir();
            }
        }
        if !is_dir && matcher.is_none_or(|m| m.matches(rela_lossy.as_ref())) {
            if let Err(SafeFsError::Io(e)) = open_regular_file(&full, true) {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    bit |= STATUS_WT_UNREADABLE;
                }
            }
        }
    }
    let mut path = rela_lossy.into_owned();
    if is_dir && !path.ends_with('/') {
        path.push('/');
    }
    if matcher.is_none_or(|m| m.matches(&path)) {
        *by_path.entry(path).or_default() |= bit;
    }
}

fn stat_matches_index_entry(
    meta: &fs::Metadata,
    stat: &gix::index::entry::Stat,
    index_timestamp_secs: i64,
) -> bool {
    // Guard against the racy-git window: if the entry's ctime or mtime is at or
    // after the index timestamp (at whole-second granularity, matching gix-status's
    // default `use_nsec = false` racy check), fall back to `open_regular_file`.
    if i64::from(stat.ctime.secs) >= index_timestamp_secs
        || i64::from(stat.mtime.secs) >= index_timestamp_secs
    {
        return false;
    }
    u32::try_from(meta.mtime()).ok() == Some(stat.mtime.secs)
        && u32::try_from(meta.mtime_nsec()).ok() == Some(stat.mtime.nsecs)
        && u32::try_from(meta.ctime()).ok() == Some(stat.ctime.secs)
        && u32::try_from(meta.ctime_nsec()).ok() == Some(stat.ctime.nsecs)
        && u32::try_from(meta.len()).ok() == Some(stat.size)
        && (meta.dev() as u32) == stat.dev
        && (meta.ino() as u32) == stat.ino
        && meta.uid() == stat.uid
        && meta.gid() == stat.gid
}

struct TrackedReadabilityCtx<'a> {
    io_workdir: &'a Path,
    display_workdir: &'a Path,
    euid: u32,
    symlinks: bool,
}

fn inspect_tracked_entry_readability(
    index: &gix::index::State,
    idx: usize,
    ctx: &TrackedReadabilityCtx<'_>,
    by_path: &mut BTreeMap<String, u32>,
    unreadable_indices: &mut Vec<usize>,
) -> Result<(), String> {
    let entry = index.entry(idx);
    if entry.stage() != gix::index::entry::Stage::Unconflicted {
        return Ok(());
    }
    if entry
        .flags
        .intersects(Flags::SKIP_WORKTREE | Flags::ASSUME_VALID)
    {
        return Ok(());
    }
    let is_regular_entry = matches!(
        entry.mode,
        gix::index::entry::Mode::FILE | gix::index::entry::Mode::FILE_EXECUTABLE
    );
    let is_symlink_as_file = !ctx.symlinks && entry.mode == gix::index::entry::Mode::SYMLINK;
    if !is_regular_entry && !is_symlink_as_file {
        return Ok(());
    }
    let raw_path = entry.path(index);
    if raw_path.contains(&0) {
        return Ok(());
    }
    let Ok(rel) = gix::path::from_bstr(raw_path) else {
        return Ok(());
    };
    let full = ctx.io_workdir.join(rel.as_ref());
    let display_full = ctx.display_workdir.join(rel.as_ref());
    let meta = match fs::symlink_metadata(&full) {
        Ok(m) => m,
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ELOOP) =>
        {
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            *by_path
                .entry(raw_path.to_str_lossy().into_owned())
                .or_default() |= STATUS_WT_UNREADABLE;
            unreadable_indices.push(idx);
            return Ok(());
        }
        Err(e) => {
            return Err(format!(
                "inspect worktree file {}: {e}",
                display_full.display()
            ));
        }
    };
    if !meta.file_type().is_file() {
        return Ok(());
    }
    let needs_open = meta.uid() != ctx.euid
        || (meta.mode() & 0o400) == 0
        || !stat_matches_index_entry(&meta, &entry.stat, index.timestamp().unix_seconds());
    if !needs_open {
        return Ok(());
    }
    match open_regular_file(&full, true) {
        Ok(_) | Err(SafeFsError::NotFound) | Err(SafeFsError::NotRegularFile) => Ok(()),
        Err(SafeFsError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            *by_path
                .entry(raw_path.to_str_lossy().into_owned())
                .or_default() |= STATUS_WT_UNREADABLE;
            unreadable_indices.push(idx);
            Ok(())
        }
        Err(e) => Err(format!(
            "inspect worktree file {}: {e}",
            display_full.display()
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UntrackedScan {
    RespectConfig,
    Mandatory,
}

struct PinnedStatusInputs<'a> {
    work_dir_fd: BorrowedFd<'a>,
    pinned_work_dir: &'a Path,
    display_work_dir: &'a Path,
    admin_dir_fd: BorrowedFd<'a>,
    head_tree_id: gix::ObjectId,
}

fn open_pinned_index(
    admin_dir_fd: &impl AsFd,
    repo: &gix::Repository,
) -> Result<gix::index::State, String> {
    const MAX_INDEX_BYTES: u64 = 64 << 20;
    let (bytes, meta) = match read_bounded_regular_file_at(admin_dir_fd, c"index", MAX_INDEX_BYTES)
    {
        Ok(pair) => pair,
        Err(SafeFsError::NotFound) => return Err("open index: index file not found".to_string()),
        Err(e) => return Err(format!("read Git index format: {e}")),
    };
    let object_hash = repo.object_hash();
    validate_index_format_bytes(&bytes, object_hash)?;
    let skip_hash = repo
        .config_snapshot()
        .boolean("index.skipHash")
        .unwrap_or(false);
    let hash_len = object_hash.len_in_bytes();
    if !skip_hash && bytes.len() >= hash_len {
        let payload_len = bytes.len() - hash_len;
        let expected = gix::ObjectId::from_bytes_or_panic(&bytes[payload_len..]);
        if !expected.is_null() {
            let mut hasher = gix::index::hash::hasher(object_hash);
            hasher.update(&bytes[..payload_len]);
            let actual = hasher
                .try_finalize()
                .map_err(|e| format!("open index: hash index: {e}"))?;
            if actual != expected {
                return Err("open index: index checksum mismatch".to_string());
            }
        }
    }
    let mtime = meta
        .modified()
        .map_err(|e| format!("open index: read index mtime: {e}"))?
        .into();
    let (state, _) = gix::index::State::from_bytes(
        &bytes,
        mtime,
        object_hash,
        gix::index::decode::Options::default(),
    )
    .map_err(|e| format!("open index: {e}"))?;
    Ok(state)
}

/// Inspect worktree status (staged, unstaged, conflicted, untracked, unreadable,
/// and optionally ignored) + index flag audit in one pass.
/// Enforces fail-closed unreadable directory checks and refuses external clean
/// filters before `gix-status` can execute them.
///
/// Honors Git's `status.showUntrackedFiles` display configuration (suitable for
/// user-facing status/listing output). Destructive and metadata-safety callers
/// must use `status_and_index_audit_mandatory_untracked` instead.
pub fn status_and_index_audit(
    opened: &OpenedRepository,
    include_ignored: bool,
    literal_paths: Option<&[&str]>,
) -> Result<(Vec<StatusChange>, IndexAudit), String> {
    status_and_index_audit_inner(
        opened,
        include_ignored,
        literal_paths,
        UntrackedScan::RespectConfig,
        None,
    )
}

/// Inspect worktree status + index flag audit with a mandatory untracked-file
/// scan independent of `status.showUntrackedFiles` display configuration.
///
/// Preserves literal-path scoping and the caller's `include_ignored` policy.
/// Required for destructive worktree/merge checks and metadata-safety audits.
pub fn status_and_index_audit_mandatory_untracked(
    opened: &OpenedRepository,
    include_ignored: bool,
    literal_paths: Option<&[&str]>,
) -> Result<(Vec<StatusChange>, IndexAudit), String> {
    status_and_index_audit_inner(
        opened,
        include_ignored,
        literal_paths,
        UntrackedScan::Mandatory,
        None,
    )
}

fn status_and_index_audit_inner(
    opened: &OpenedRepository,
    include_ignored: bool,
    literal_paths: Option<&[&str]>,
    untracked: UntrackedScan,
    pinned: Option<PinnedStatusInputs<'_>>,
) -> Result<(Vec<StatusChange>, IndexAudit), String> {
    if let Some(paths) = literal_paths {
        for p in paths {
            validate_literal_path(p)?;
        }
    }
    let mut index: gix::index::State = match &pinned {
        Some(pin) => open_pinned_index(&pin.admin_dir_fd, &opened.repo)?,
        None => {
            validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())?;
            opened
                .repo
                .open_index()
                .map_err(|e| format!("open index: {e}"))?
                .into()
        }
    };

    let mut audit = IndexAudit::default();
    for entry in index.entries() {
        if entry.flags.contains(Flags::ASSUME_VALID) {
            if !audit.has_assume_valid {
                audit.has_assume_valid = true;
                audit.assume_valid_path = Some(entry.path(&index).to_str_lossy().into_owned());
            }
        }
        if entry.flags.contains(Flags::SKIP_WORKTREE) {
            audit.has_skip_worktree = true;
        }
        if entry.flags.contains(Flags::INTENT_TO_ADD) {
            audit.has_intent_to_add = true;
        }
        if entry.mode == gix::index::entry::Mode::COMMIT {
            audit.has_gitlink = true;
        }
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            audit.has_conflicts = true;
        }
    }

    let ignore_case = effective_ignore_case(opened)?;

    // ADR-0008: Fail closed on unreadable worktree directories before status scan
    // (both for full scans and for `literal_paths` prefixes).
    match (literal_paths, &pinned) {
        (None, Some(pin)) => check_readable_directories_from_fd(
            opened,
            &pin.work_dir_fd,
            pin.pinned_work_dir,
            pin.display_work_dir,
            &index,
            include_ignored,
        )?,
        (None, None) => check_readable_directories(opened, &index, include_ignored)?,
        (Some(paths), _) => {
            check_readable_path_directories(opened, &index, paths, include_ignored, ignore_case)?
        }
    }
    if literal_paths.is_some_and(<[&str]>::is_empty) {
        return Ok((Vec::new(), audit));
    }

    let (io_workdir, display_workdir) = match &pinned {
        Some(pin) => (pin.pinned_work_dir, pin.display_work_dir),
        None => {
            let wd = opened
                .work_dir
                .as_deref()
                .ok_or_else(|| "inspect worktree directories: bare repository".to_string())?;
            (wd, wd)
        }
    };

    // ADR-0008: `gix::Repository::status` checks worktree `.gitattributes` and runs
    // `gix-filter`'s clean pipeline; preflight with WorktreeThenIdMapping
    // and fail closed on any attribute error so uncommitted `.gitattributes` cannot bypass!
    let ext_filters = configured_external_filters(&opened.effective_records);
    if !ext_filters.is_empty() {
        let index_paths = index
            .entries()
            .iter()
            .map(|entry| entry.path(&index).as_ref());
        match &pinned {
            Some(pin) => preflight_worktree_path_ancestors_from_fd(
                &pin.work_dir_fd,
                pin.display_work_dir,
                index_paths,
            )?,
            None => preflight_worktree_path_ancestors(io_workdir, index_paths)?,
        }
        let mut attr_stack = build_attributes_stack_with_workdir(
            &opened.repo,
            &opened.info_rules,
            &index,
            gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
            io_workdir,
        )
        .map_err(|e| format!("load status attributes: {e}"))?;
        let mut attr_out = attr_stack.selected_attribute_matches(["filter"]);
        for entry in index.entries() {
            let p = entry.path(&index);
            let plat = attr_stack
                .at_entry(
                    p,
                    Some(gix::objs::tree::EntryKind::Blob.into()),
                    &opened.repo.objects,
                )
                .map_err(|e| format!("read status attributes for '{}': {e}", p))?;
            plat.matching_attributes(&mut attr_out);
            if let Some(m) = attr_out.iter_selected().next() {
                if let gix::attrs::StateRef::Value(v) = m.assignment.state {
                    let name = v.as_bstr().to_str_lossy();
                    if let Some(ops) = ext_filters.get(name.as_ref()) {
                        if ops.contains("clean") || ops.contains("process") {
                            return Err(format!(
                                "path '{}' requires external filter '{}'; tasks does not execute external filters",
                                p, name
                            ));
                        }
                    }
                }
            }
        }
    }

    let matcher = literal_paths.map(LiteralPathMatcher::new);
    let euid = crate::sys::geteuid();
    let symlinks = match opened
        .effective_records
        .iter()
        .rev()
        .find(|rec| rec.key == "core.symlinks")
    {
        Some(rec) => {
            parse_git_bool(rec.value.as_deref()).map_err(|e| format!("core.symlinks: {e}"))?
        }
        None => true,
    };

    // Detect unreadable tracked regular files (and tracked symlinks materialized
    // as regular files when `core.symlinks=false`) in scope so we emit
    // STATUS_WT_UNREADABLE cleanly rather than letting `gix-status` abort on
    // PermissionDenied or skip them when `core.trustctime=false`.
    let readability_ctx = TrackedReadabilityCtx {
        io_workdir,
        display_workdir,
        euid,
        symlinks,
    };
    let mut by_path: BTreeMap<String, u32> = BTreeMap::new();
    let mut unreadable_indices: Vec<usize> = Vec::new();
    match literal_paths {
        None => {
            for idx in 0..index.entries().len() {
                inspect_tracked_entry_readability(
                    &index,
                    idx,
                    &readability_ctx,
                    &mut by_path,
                    &mut unreadable_indices,
                )?;
            }
        }
        Some(paths) => {
            let m = matcher.as_ref().expect("matcher present for literal_paths");
            let mut seen_paths: HashSet<&str> = HashSet::with_capacity(paths.len());
            let mut prefix_buf: Vec<u8> = Vec::new();
            for &p in paths {
                if !seen_paths.insert(p) || m.has_strict_ancestor(p) {
                    continue;
                }
                if let Some(idx) = index.entry_index_by_path_and_stage(
                    p.as_bytes().as_bstr(),
                    gix::index::entry::Stage::Unconflicted,
                ) {
                    inspect_tracked_entry_readability(
                        &index,
                        idx,
                        &readability_ctx,
                        &mut by_path,
                        &mut unreadable_indices,
                    )?;
                } else {
                    prefix_buf.clear();
                    prefix_buf.extend_from_slice(p.as_bytes());
                    prefix_buf.push(b'/');
                    if let Some(range) = index.prefixed_entries_range(prefix_buf.as_bstr()) {
                        for idx in range {
                            inspect_tracked_entry_readability(
                                &index,
                                idx,
                                &readability_ctx,
                                &mut by_path,
                                &mut unreadable_indices,
                            )?;
                        }
                    }
                }
            }
        }
    }

    let show_untracked = match untracked {
        UntrackedScan::Mandatory => gix::status::UntrackedFiles::Collapsed,
        UntrackedScan::RespectConfig => {
            let snap = opened.repo.config_snapshot();
            snap.string("status.showUntrackedFiles")
                .map(|value| {
                    gix::config::tree::Status::SHOW_UNTRACKED_FILES
                        .try_into_show_untracked_files(value)
                        .map_err(|e| format!("init status: {e}"))
                })
                .transpose()?
                .unwrap_or_default()
        }
    };
    let mut dirwalk_opts = if matches!(show_untracked, gix::status::UntrackedFiles::None) {
        None
    } else {
        let opts = opened
            .repo
            .dirwalk_options()
            .map_err(|e| format!("init status: {e}"))?;
        let mode = if literal_paths.is_some() {
            EmissionMode::Matching
        } else {
            EmissionMode::CollapseDirectory
        };
        let opts = opts.emit_untracked(mode);
        Some(if include_ignored {
            opts.emit_ignored(Some(mode))
        } else {
            opts.emit_ignored(None)
        })
    };

    let broad_paths = literal_paths.filter(|paths| paths.len() > BROAD_PATHSPEC_THRESHOLD);
    let patterns: Vec<BString> = match (literal_paths, broad_paths) {
        (_, Some(paths)) => build_broad_pathspecs(io_workdir, paths, ignore_case)?,
        (Some(paths), None) => paths
            .iter()
            .map(|p| BString::from(format!(":(literal){p}")))
            .collect(),
        (None, _) => Vec::new(),
    };

    if let Some(paths) = broad_paths {
        let m = matcher.as_ref().expect("matcher present for literal_paths");
        let (ancestor_dirs, ancestor_dirs_ci) = collect_ancestor_dirs(paths, ignore_case);

        // In broad-pathspec mode, mark tracked entries outside `literal_paths`
        // as `ASSUME_VALID` in our in-memory index copy so unrelated `chmod 000`
        // files within the broader scan scope do not abort `gix-status`, while
        // preserving directory traversal if an ancestor file was replaced by a
        // directory on disk.
        let mut out_of_scope_indices: Vec<usize> = Vec::new();
        let mut scratch_by_path: BTreeMap<String, u32> = BTreeMap::new();
        for idx in 0..index.entries().len() {
            let raw_path = index.entry(idx).path(&index);
            let path_lossy = raw_path.to_str_lossy();
            if m.matches(path_lossy.as_ref()) {
                continue;
            }
            let is_ancestor = ancestor_dirs.contains(path_lossy.as_ref())
                || (ignore_case
                    && !ancestor_dirs_ci.is_empty()
                    && ancestor_dirs_ci.contains(&raw_path.as_bytes().to_ascii_lowercase()));
            if is_ancestor {
                inspect_tracked_entry_readability(
                    &index,
                    idx,
                    &readability_ctx,
                    &mut scratch_by_path,
                    &mut out_of_scope_indices,
                )?;
            } else {
                out_of_scope_indices.push(idx);
            }
        }

        if !unreadable_indices.is_empty() || !out_of_scope_indices.is_empty() {
            let entries = index.entries_mut();
            for idx in unreadable_indices.drain(..) {
                entries[idx].flags |= Flags::ASSUME_VALID;
            }
            for idx in out_of_scope_indices {
                entries[idx].flags |= Flags::ASSUME_VALID;
            }
        }

        // Run the directory walk with a strictly scoped delegate so `gix-dir`
        // never recurses into unreferenced directories (e.g. `storage/` or
        // sibling subdirectories under a collapsed parent).
        if let Some(custom_dirwalk_opts) = dirwalk_opts.take() {
            let custom_dirwalk_opts = custom_dirwalk_opts.empty_patterns_match_prefix(false);
            let should_interrupt = AtomicBool::new(false);
            let mut delegate = ScopedDirwalkDelegate {
                matcher: m,
                ancestor_dirs: &ancestor_dirs,
                ancestor_dirs_ci: &ancestor_dirs_ci,
                ignore_case,
                include_ignored,
                entries: Vec::new(),
            };
            run_status_dirwalk(
                opened,
                io_workdir,
                &index,
                &patterns,
                &should_interrupt,
                custom_dirwalk_opts,
                &mut delegate,
            )?;
            for entry in &delegate.entries {
                record_dirwalk_entry(entry, io_workdir, include_ignored, Some(m), &mut by_path);
            }
        }
    } else if !unreadable_indices.is_empty() {
        let entries = index.entries_mut();
        for idx in unreadable_indices {
            entries[idx].flags |= Flags::ASSUME_VALID;
        }
    }

    let head_tree_override = pinned.as_ref().map(|pin| pin.head_tree_id);
    run_status_tree_index(
        opened,
        io_workdir,
        &index,
        head_tree_override,
        &patterns,
        &mut by_path,
    )?;

    let iw_items = run_status_index_worktree(
        opened,
        io_workdir,
        &index,
        &patterns,
        dirwalk_opts,
        pinned.is_none(),
    )?;
    for iw in iw_items {
        match iw {
            IwItem::Modification {
                rela_path, status, ..
            } => {
                use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
                let bit = match status {
                    EntryStatus::Conflict { .. } => STATUS_CONFLICTED,
                    EntryStatus::Change(Change::Removed) => STATUS_WT_DELETED,
                    EntryStatus::Change(Change::Type { .. }) => STATUS_WT_TYPECHANGE,
                    EntryStatus::Change(Change::Modification { .. })
                    | EntryStatus::Change(Change::SubmoduleModification(_)) => STATUS_WT_MODIFIED,
                    EntryStatus::IntentToAdd => STATUS_WT_NEW,
                    EntryStatus::NeedsUpdate(_) => 0,
                };
                if bit != 0 {
                    *by_path
                        .entry(rela_path.to_str_lossy().into_owned())
                        .or_default() |= bit;
                }
            }
            IwItem::DirectoryContents { entry, .. } => {
                record_dirwalk_entry(
                    &entry,
                    io_workdir,
                    include_ignored,
                    matcher.as_ref(),
                    &mut by_path,
                );
            }
            IwItem::Rewrite { dirwalk_entry, .. } => {
                *by_path
                    .entry(dirwalk_entry.rela_path.to_str_lossy().into_owned())
                    .or_default() |= STATUS_WT_MODIFIED;
            }
        }
    }

    // Filter to exact literal paths when requested.
    let mut changes: Vec<StatusChange> = by_path
        .into_iter()
        .filter(|(p, _)| matcher.as_ref().is_none_or(|m| m.matches(p)))
        .map(|(path, status)| StatusChange { path, status })
        .collect();
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((changes, audit))
}

fn status_is_dir_to_mode(is_dir: bool) -> gix::index::entry::Mode {
    if is_dir {
        gix::index::entry::Mode::DIR
    } else {
        gix::index::entry::Mode::FILE
    }
}

fn status_tree_index_rewrites(
    repo: &gix::Repository,
) -> Result<Option<gix::diff::Rewrites>, String> {
    use gix::config::tree::{Diff, Status};
    use gix::diff::rename::Tracking;

    let snap = repo.config_snapshot();
    let mut tracking = Status::RENAMES
        .try_into_renames(snap.try_boolean(Status::RENAMES))
        .map_err(|e| format!("read status.renames: {e}"))?;
    if tracking.is_none() {
        tracking = Diff::RENAMES
            .try_into_renames(snap.try_boolean(Diff::RENAMES))
            .map_err(|e| format!("read diff.renames: {e}"))?;
    }
    let copies = match tracking {
        Some(Tracking::Disabled) => return Ok(None),
        Some(Tracking::RenamesAndCopies) => Some(gix::diff::rewrites::Copies::default()),
        _ => None,
    };
    let mut limit = Status::RENAME_LIMIT
        .try_into_usize(snap.try_integer(Status::RENAME_LIMIT))
        .map_err(|e| format!("read status.renameLimit: {e}"))?;
    if limit.is_none() {
        limit = Diff::RENAME_LIMIT
            .try_into_usize(snap.try_integer(Diff::RENAME_LIMIT))
            .map_err(|e| format!("read diff.renameLimit: {e}"))?;
    }
    let default = gix::diff::Rewrites::default();
    Ok(Some(gix::diff::Rewrites {
        copies,
        limit: limit.unwrap_or(default.limit),
        ..default
    }))
}

fn build_status_pathspec(
    opened: &OpenedRepository,
    workdir: &Path,
    patterns: &[BString],
    empty_patterns_match_prefix: bool,
    index: &gix::index::State,
) -> Result<(gix::pathspec::Search, Option<AttributesStack>), String> {
    let mut needs_attrs = false;
    let pathspec = gix::Pathspec::new(
        &opened.repo,
        empty_patterns_match_prefix,
        patterns,
        true,
        || {
            needs_attrs = true;
            Ok(gix::worktree::Stack::new(
                workdir,
                gix::worktree::stack::State::AttributesStack(
                    gix::worktree::stack::state::Attributes::new(
                        gix::attrs::Search::default(),
                        None,
                        gix::worktree::stack::state::attributes::Source::IdMapping,
                        gix::attrs::search::MetadataCollection::default(),
                    ),
                ),
                gix::glob::pattern::Case::Sensitive,
                Vec::new(),
                Vec::new(),
            ))
        },
    )
    .map_err(|e| format!("build status pathspec: {e}"))?;
    let (search, _) = pathspec.into_parts();
    let attr_stack = if needs_attrs {
        Some(build_attributes_stack_with_workdir(
            &opened.repo,
            &opened.info_rules,
            index,
            gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
            workdir,
        )?)
    } else {
        None
    };
    Ok((search, attr_stack))
}

fn run_status_dirwalk(
    opened: &OpenedRepository,
    workdir: &Path,
    index: &gix::index::State,
    patterns: &[BString],
    should_interrupt: &AtomicBool,
    options: gix::dirwalk::Options,
    delegate: &mut dyn gix::dir::walk::Delegate,
) -> Result<(), String> {
    let mut excludes = build_excludes_stack_with_workdir(
        &opened.repo,
        &opened.info_rules,
        index,
        None,
        gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
        workdir,
    )
    .map_err(|e| format!("run status dirwalk: {e}"))?;
    let (mut search, mut attr_stack) =
        build_status_pathspec(opened, workdir, patterns, false, index)
            .map_err(|e| format!("run status dirwalk: {e}"))?;

    let cwd = opened.repo.current_dir();
    let git_dir_realpath =
        gix::path::realpath_opts(&opened.git_dir, cwd, gix::path::realpath::MAX_SYMLINKS)
            .map_err(|e| format!("run status dirwalk: {e}"))?;
    let fs_caps = opened
        .repo
        .filesystem_options()
        .map_err(|e| format!("run status dirwalk: {e}"))?;
    let accelerate_lookup = fs_caps.ignore_case.then(|| index.prepare_icase_backing());

    gix::dir::walk(
        workdir,
        gix::dir::walk::Context {
            should_interrupt: Some(should_interrupt),
            git_dir_realpath: git_dir_realpath.as_ref(),
            current_dir: cwd,
            index,
            ignore_case_index_lookup: accelerate_lookup.as_ref(),
            pathspec: &mut search,
            pathspec_attributes: &mut |relative_path, case, is_dir, out| {
                let stack = attr_stack
                    .as_mut()
                    .expect("can only be called if attributes are used in patterns");
                stack
                    .set_case(case)
                    .at_entry(
                        relative_path,
                        Some(status_is_dir_to_mode(is_dir)),
                        &opened.repo.objects,
                    )
                    .is_ok_and(|platform| platform.matching_attributes(out))
            },
            excludes: Some(&mut excludes),
            objects: &opened.repo.objects,
            explicit_traversal_root: Some(workdir),
        },
        gix::dir::walk::Options::from(options),
        delegate,
    )
    .map_err(|e| format!("run status dirwalk: {e}"))?;
    Ok(())
}

fn run_status_tree_index(
    opened: &OpenedRepository,
    workdir: &Path,
    worktree_index: &gix::index::State,
    head_tree_override: Option<gix::ObjectId>,
    patterns: &[BString],
    by_path: &mut BTreeMap<String, u32>,
) -> Result<(), String> {
    let head_tree_id = match head_tree_override {
        Some(id) => id,
        None => opened
            .repo
            .head_tree_id_or_empty()
            .map_err(|e| format!("run status: {e}"))?
            .detach(),
    };
    let tree_index: gix::index::State = opened
        .repo
        .index_from_tree(&head_tree_id)
        .map_err(|e| format!("run status: {e}"))?
        .into();
    let rewrites = status_tree_index_rewrites(&opened.repo)?;

    let mut prepared_cache = if rewrites.is_some() {
        let prepared = build_id_mapping_worktree_attributes_stack(
            &opened.repo,
            &opened.info_rules,
            worktree_index,
        )
        .map_err(|e| format!("run status: {e}"))?;
        let objects = prepared.objects(&opened.repo);
        let cache = gix::diff::resource_cache(
            &opened.repo,
            gix::diff::blob::pipeline::Mode::ToGit,
            prepared.stack,
            Default::default(),
        )
        .map_err(|e| format!("run status: {e}"))?;
        Some((cache, objects))
    } else {
        None
    };

    let (mut search, mut attr_stack) =
        build_status_pathspec(opened, workdir, patterns, false, worktree_index)?;

    gix::diff::index(
        &tree_index,
        worktree_index,
        |change| -> gix::Result<gix::diff::index::Action> {
            use gix::diff::index::ChangeRef;
            match change {
                ChangeRef::Addition { location, .. } => {
                    *by_path
                        .entry(location.to_str_lossy().into_owned())
                        .or_default() |= STATUS_INDEX_NEW;
                }
                ChangeRef::Deletion { location, .. } => {
                    *by_path
                        .entry(location.to_str_lossy().into_owned())
                        .or_default() |= STATUS_INDEX_DELETED;
                }
                ChangeRef::Modification {
                    location,
                    previous_entry_mode,
                    entry_mode,
                    ..
                } => {
                    let prev_kind = previous_entry_mode.to_tree_entry_mode().map(|m| m.kind());
                    let next_kind = entry_mode.to_tree_entry_mode().map(|m| m.kind());
                    let bit = if prev_kind != next_kind {
                        STATUS_INDEX_TYPECHANGE
                    } else {
                        STATUS_INDEX_MODIFIED
                    };
                    *by_path
                        .entry(location.to_str_lossy().into_owned())
                        .or_default() |= bit;
                }
                ChangeRef::Rewrite { location, .. } => {
                    *by_path
                        .entry(location.to_str_lossy().into_owned())
                        .or_default() |= STATUS_INDEX_MODIFIED;
                }
            }
            Ok(std::ops::ControlFlow::Continue(()))
        },
        rewrites
            .zip(prepared_cache.as_mut())
            .map(
                |(rewrites, (resource_cache, objects))| gix::diff::index::RewriteOptions {
                    resource_cache,
                    find: objects,
                    rewrites,
                },
            ),
        &mut search,
        &mut |relative_path, case, is_dir, out| {
            let stack = attr_stack.as_mut().expect("initialized in advance");
            stack
                .set_case(case)
                .at_entry(
                    relative_path,
                    Some(status_is_dir_to_mode(is_dir)),
                    &opened.repo.objects,
                )
                .is_ok_and(|platform| platform.matching_attributes(out))
        },
    )
    .map_err(|e| format!("run status: {e}"))?;

    Ok(())
}

struct CollectIwItems {
    items: Vec<IwItem>,
}

impl<'index> gix::status::plumbing::index_as_worktree_with_renames::VisitEntry<'index>
    for CollectIwItems
{
    type ContentChange = ();
    type SubmoduleStatus = gix::submodule::Status;

    fn visit_entry(
        &mut self,
        entry: gix::status::plumbing::index_as_worktree_with_renames::Entry<
            'index,
            Self::ContentChange,
            Self::SubmoduleStatus,
        >,
    ) {
        self.items.push(IwItem::from(entry));
    }
}

#[derive(Clone)]
enum AuditSubmoduleStatus {
    Builtin(Box<gix::status::index_worktree::BuiltinSubmoduleStatus>),
    Noop,
}

impl gix::status::plumbing::index_as_worktree::traits::SubmoduleStatus for AuditSubmoduleStatus {
    type Output = gix::submodule::Status;

    fn status(
        &mut self,
        entry: &gix::index::Entry,
        rela_path: &gix::bstr::BStr,
    ) -> gix::Result<Option<Self::Output>> {
        match self {
            AuditSubmoduleStatus::Builtin(inner) => inner.status(entry, rela_path),
            AuditSubmoduleStatus::Noop => Ok(None),
        }
    }
}

#[derive(Clone)]
struct InfoRulesFastEq {
    workdir: PathBuf,
    path_backing: Arc<[u8]>,
    objects: gix::OdbHandleArc,
    object_hash: gix::hash::Kind,
    filter_opts: gix::filter::plumbing::pipeline::Options,
    attr_seed: AttributesStackSeed,
    core_symlinks: bool,
}

impl gix::status::plumbing::index_as_worktree::traits::CompareBlobs for InfoRulesFastEq {
    type Output = ();

    fn compare_blobs<'a, 'b>(
        &mut self,
        entry: &gix::index::Entry,
        worktree_file_size: u64,
        data: impl gix::status::plumbing::index_as_worktree::traits::ReadData<'a>,
        buf: &mut Vec<u8>,
    ) -> gix::Result<Option<Self::Output>> {
        if u64::from(entry.stat.size) != worktree_file_size
            && (entry.id.is_empty_blob() || entry.stat.size != 0)
        {
            return Ok(Some(()));
        }

        let rela_path = entry.path_in(&self.path_backing);
        let rel_os = gix::path::from_bstr(rela_path)?;
        let full_path = self.workdir.join(rel_os.as_ref());

        // Symlink entries do not run `.gitattributes` filters; delegate to
        // `gix_status`'s built-in symlink reader.
        if entry.mode == gix::index::entry::Mode::SYMLINK
            && (self.core_symlinks
                || fs::symlink_metadata(&full_path)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false))
        {
            let mut stream = data.stream_worktree_file()?;
            let bytes = match stream.as_bytes() {
                Some(bytes) => bytes,
                None => {
                    buf.clear();
                    io::Read::read_to_end(&mut stream, buf)
                        .map_err(gix::error::Error::from_error)?;
                    buf.as_slice()
                }
            };
            let file_hash = gix::objs::compute_hash(entry.id.kind(), gix::objs::Kind::Blob, bytes)
                .map_err(gix::error::Error::from_error)?;
            return Ok((entry.id != file_hash).then_some(()));
        }

        let mut attr_stack = self
            .attr_seed
            .build()
            .map_err(|e| gix::error::Error::from_error(io::Error::other(e)))?;
        let platform = attr_stack
            .at_entry(rela_path, Some(entry.mode), &self.objects)
            .map_err(|e| gix::error::Error::from_error(io::Error::other(e)))?;
        let file = fs::File::open(&full_path).map_err(gix::error::Error::from_error)?;
        let mut filter = gix::filter::plumbing::Pipeline::new(
            Default::default(),
            self.object_hash,
            self.filter_opts.clone(),
        );
        let outcome = filter
            .convert_to_git(
                file,
                rel_os.as_ref(),
                &mut |_path, attrs| {
                    platform.matching_attributes(attrs);
                },
                &mut |blob_buf| {
                    self.objects
                        .find_blob(&entry.id, blob_buf)
                        .map(|_| Some(()))
                },
            )
            .map_err(gix::error::Error::from_error)?;

        let file_hash = match outcome {
            gix::filter::plumbing::pipeline::convert::ToGitOutcome::Buffer(bytes) => Some(
                gix::objs::compute_hash(entry.id.kind(), gix::objs::Kind::Blob, bytes)
                    .map_err(gix::error::Error::from_error)?,
            ),
            gix::filter::plumbing::pipeline::convert::ToGitOutcome::Process(mut stream) => {
                buf.clear();
                io::Read::read_to_end(&mut stream, buf).map_err(gix::error::Error::from_error)?;
                Some(
                    gix::objs::compute_hash(entry.id.kind(), gix::objs::Kind::Blob, buf)
                        .map_err(gix::error::Error::from_error)?,
                )
            }
            gix::filter::plumbing::pipeline::convert::ToGitOutcome::Unchanged(mut stream) => {
                match gix::objs::compute_stream_hash(
                    entry.id.kind(),
                    gix::objs::Kind::Blob,
                    &mut stream,
                    worktree_file_size,
                    &mut gix::progress::Discard,
                    &AtomicBool::new(false),
                ) {
                    Ok(hash) => Some(hash),
                    Err(err)
                        if err
                            .downcast_any_ref::<io::Error>()
                            .is_some_and(|e| e.kind() == io::ErrorKind::UnexpectedEof) =>
                    {
                        None
                    }
                    Err(err) => return Err(err),
                }
            }
        };

        Ok(match file_hash {
            Some(hash) => (entry.id != hash).then_some(()),
            None => Some(()),
        })
    }
}

fn run_status_index_worktree(
    opened: &OpenedRepository,
    workdir: &Path,
    index: &gix::index::State,
    patterns: &[BString],
    dirwalk_opts: Option<gix::dirwalk::Options>,
    use_builtin_submodules: bool,
) -> Result<Vec<IwItem>, String> {
    let resource_stack = build_status_excludes_resource_stack_with_workdir(
        &opened.repo,
        &opened.info_rules,
        index,
        gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
        None,
        workdir,
    )
    .map_err(|e| format!("run status: {e}"))?;
    let objects = opened
        .repo
        .objects
        .clone()
        .into_arc()
        .map_err(|e| format!("run status: {e}"))?;

    let (search, _) = build_status_pathspec(opened, workdir, patterns, false, index)?;

    let cwd = opened.repo.current_dir();
    let git_dir_realpath = if use_builtin_submodules {
        std::borrow::Cow::Owned(
            gix::path::realpath_opts(&opened.git_dir, cwd, gix::path::realpath::MAX_SYMLINKS)
                .map_err(|e| format!("run status: {e}"))?,
        )
    } else {
        std::borrow::Cow::Borrowed(opened.git_dir.as_path())
    };
    let fs_caps = opened
        .repo
        .filesystem_options()
        .map_err(|e| format!("run status: {e}"))?;
    let fscache = opened
        .repo
        .config_snapshot()
        .try_boolean(gix::config::tree::Core::FS_CACHE)
        .map_err(|e| format!("run status: {e}"))?
        .unwrap_or(cfg!(windows));
    let accelerate_lookup = fs_caps.ignore_case.then(|| index.prepare_icase_backing());
    let stat_options = opened
        .repo
        .stat_options()
        .map_err(|e| format!("run status: {e}"))?;
    let resource_cache = gix::diff::resource_cache(
        &opened.repo,
        gix::diff::blob::pipeline::Mode::ToGit,
        resource_stack,
        gix::diff::blob::pipeline::WorktreeRoots {
            old_root: None,
            new_root: Some(workdir.to_owned()),
        },
    )
    .map_err(|e| format!("run status: {e}"))?;
    let attr_seed = build_attributes_stack_seed_with_workdir(
        &opened.repo,
        &opened.info_rules,
        index,
        gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
        workdir,
    )
    .map_err(|e| format!("run status: {e}"))?;
    let filter_opts = safe_filter_options_from_records(&opened.effective_records)
        .map_err(|e| format!("run status: {e}"))?;
    let compare = InfoRulesFastEq {
        workdir: workdir.to_owned(),
        path_backing: Arc::from(index.path_backing()),
        objects: objects.clone(),
        object_hash: opened.repo.object_hash(),
        filter_opts,
        attr_seed,
        core_symlinks: fs_caps.symlink,
    };
    let submodule = if use_builtin_submodules {
        AuditSubmoduleStatus::Builtin(Box::new(
            gix::status::index_worktree::BuiltinSubmoduleStatus::new(
                opened.repo.clone().into_sync(),
                gix::status::Submodule::default(),
            )
            .map_err(|e| format!("run status: {e}"))?,
        ))
    } else {
        AuditSubmoduleStatus::Noop
    };
    let should_interrupt = AtomicBool::new(false);
    let mut collect = CollectIwItems { items: Vec::new() };
    let mut progress = gix::progress::Discard;

    gix::status::plumbing::index_as_worktree_with_renames(
        index,
        workdir,
        &mut collect,
        compare,
        submodule,
        objects,
        &mut progress,
        gix::status::plumbing::index_as_worktree_with_renames::Context {
            pathspec: search,
            resource_cache,
            should_interrupt: &should_interrupt,
            dirwalk: gix::status::plumbing::index_as_worktree_with_renames::DirwalkContext {
                git_dir_realpath: git_dir_realpath.as_ref(),
                current_dir: cwd,
                ignore_case_index_lookup: accelerate_lookup.as_ref(),
            },
        },
        gix::status::plumbing::index_as_worktree_with_renames::Options {
            sorting: None,
            tracked_file_modifications: gix::status::plumbing::index_as_worktree::Options {
                fs: fs_caps,
                thread_limit: gix::status::plumbing::index_as_worktree::Options::default()
                    .thread_limit,
                stat: stat_options,
                fscache,
            },
            fscache,
            dirwalk: dirwalk_opts.map(Into::into),
            rewrites: None,
        },
    )
    .map_err(|e| format!("run status: {e}"))?;

    Ok(collect.items)
}

const OPERATION_MARKERS: &[(&str, &CStr)] = &[
    ("MERGE_HEAD", c"MERGE_HEAD"),
    ("CHERRY_PICK_HEAD", c"CHERRY_PICK_HEAD"),
    ("REVERT_HEAD", c"REVERT_HEAD"),
    ("rebase-merge", c"rebase-merge"),
    ("rebase-apply", c"rebase-apply"),
    ("sequencer", c"sequencer"),
    ("BISECT_START", c"BISECT_START"),
    ("index.lock", c"index.lock"),
    ("HEAD.lock", c"HEAD.lock"),
];

pub fn require_idle(opened: &OpenedRepository, allow_marker: Option<&str>) -> Result<(), String> {
    for &(marker, _) in OPERATION_MARKERS {
        if allow_marker == Some(marker) {
            continue;
        }
        let p = opened.git_dir.join(marker);
        match fs::symlink_metadata(&p) {
            Ok(_) => {
                let loc = opened.work_dir.as_deref().unwrap_or(&opened.git_dir);
                return Err(format!(
                    "Git operation in progress at {}: {marker}",
                    loc.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("check operation marker {marker}: {e}")),
        }
    }
    Ok(())
}

fn require_idle_at(
    git_dir_fd: &impl AsFd,
    display_loc: &Path,
    allow_marker: Option<&str>,
) -> Result<(), String> {
    for &(marker, c_marker) in OPERATION_MARKERS {
        if allow_marker == Some(marker) {
            continue;
        }
        match sys::fstatat_nofollow(git_dir_fd, c_marker) {
            Ok(Some(_)) => {
                return Err(format!(
                    "Git operation in progress at {}: {marker}",
                    display_loc.display()
                ));
            }
            Ok(None) => {}
            Err(e) => return Err(format!("check operation marker {marker}: {e}")),
        }
    }
    Ok(())
}

/// Write a tree object representing the current on-disk index of `opened`,
/// refusing unresolved conflict stages.
pub fn write_index_tree(opened: &OpenedRepository) -> Result<gix::ObjectId, String> {
    validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())?;
    let index = opened
        .repo
        .open_index()
        .map_err(|e| format!("open index: {e}"))?;
    if index
        .entries()
        .iter()
        .any(|e| e.stage() != gix::index::entry::Stage::Unconflicted)
    {
        return Err("index has unresolved conflicts".to_string());
    }
    let mut editor = opened
        .repo
        .empty_tree()
        .edit()
        .map_err(|e| format!("create tree editor: {e}"))?;
    for entry in index.entries() {
        let path = entry.path(&index);
        let kind = entry
            .mode
            .to_tree_entry_mode()
            .ok_or_else(|| format!("unsupported index entry mode for {path}"))?
            .kind();
        editor
            .upsert(path, kind, entry.id)
            .map_err(|e| format!("insert index entry {path}: {e}"))?;
    }
    let tree_id = editor
        .write()
        .map_err(|e| format!("write index tree: {e}"))?
        .detach();
    Ok(tree_id)
}

/// Compare the on-disk index tree of `opened` against `commit_id`'s root tree.
pub fn index_matches_commit(
    opened: &OpenedRepository,
    commit_id: gix::ObjectId,
) -> Result<bool, String> {
    let idx_tree = write_index_tree(opened)?;
    let commit_tree = opened
        .repo
        .find_commit(commit_id)
        .map_err(|e| format!("lookup commit {commit_id}: {e}"))?
        .tree_id()
        .map_err(|e| format!("read commit tree: {e}"))?
        .detach();
    Ok(idx_tree == commit_tree)
}

#[cfg(test)]
fn check_no_nested_git_repos(root: &Path) -> Result<(), String> {
    let root_fd = open_dir_checked(root, true)?;
    check_no_nested_git_repos_from_fd(&root_fd, root, true)
}

fn check_no_nested_git_repos_from_fd(
    dir_fd: &impl AsFd,
    dir_path: &Path,
    is_root: bool,
) -> Result<(), String> {
    let names = sys::read_dir_entry_names(dir_fd)
        .map_err(|e| format!("inspect worktree directories: {}: {e}", dir_path.display()))?;
    for c_name in names {
        if c_name.as_bytes().eq_ignore_ascii_case(b".git") {
            if !is_root {
                return Err(format!("nested Git repository at {}", dir_path.display()));
            }
            continue;
        }
        let child_path = dir_path.join(OsStr::from_bytes(c_name.as_bytes()));
        let Some(kind) = sys::fstatat_nofollow(dir_fd, &c_name).map_err(|e| {
            format!(
                "inspect worktree directories: {}: {e}",
                child_path.display()
            )
        })?
        else {
            continue;
        };
        if kind != EntryKind::Dir {
            continue;
        }
        let child_fd = openat_dir_checked(dir_fd, &c_name, &child_path)?;
        check_no_nested_git_repos_from_fd(&child_fd, &child_path, false)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Safe worktree removal
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedWorktreePaths {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub work_dir: PathBuf,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn remove_worktree_with_config(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    expected: &ExpectedWorktreePaths,
    expected_head: &HeadInfo,
    discard_ignored: bool,
    config_override: Option<&[ConfigRecord]>,
    expected_identity: Option<&VerifiedWorktreeIdentity>,
) -> Result<(), String> {
    let cwd = std::env::current_dir().ok();
    remove_worktree_with_cwd_and_config(
        opened,
        env,
        name,
        expected,
        expected_head,
        discard_ignored,
        cwd.as_deref(),
        config_override,
        expected_identity,
    )
}

fn strip_trailing_slashes(path: &Path) -> &Path {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    Path::new(OsStr::from_bytes(&bytes[..end]))
}

fn open_worktree_dir_nofollow(want_path: &Path) -> Result<OpenedDirAt, String> {
    open_dir_nofollow_from_root(want_path).map_err(|e| {
        if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            "worktree path is not a real directory".to_string()
        } else {
            e.to_string()
        }
    })
}

fn check_expected_work_dir_binding(
    expected_work_dir: &Path,
    want_path: &Path,
    expected_id: FileIdentity,
    is_recheck: bool,
) -> Result<(), String> {
    let trimmed = strip_trailing_slashes(expected_work_dir);
    let exp_meta = fs::symlink_metadata(trimmed).map_err(|e| {
        if is_recheck {
            "worktree directory identity changed".to_string()
        } else {
            e.to_string()
        }
    })?;
    if !exp_meta.is_dir() || exp_meta.file_type().is_symlink() {
        return Err(if is_recheck {
            "worktree directory identity changed".to_string()
        } else {
            "worktree path is not a real directory".to_string()
        });
    }
    if FileIdentity::from_metadata(&exp_meta) != expected_id {
        return Err("worktree directory identity changed".to_string());
    }
    let exp_canon =
        fs::canonicalize(trimmed).map_err(|_| "worktree directory identity changed".to_string())?;
    if exp_canon != want_path {
        return Err("worktree directory identity changed".to_string());
    }
    Ok(())
}

fn check_expected_admin_dir_binding(
    opened_common_dir: &Path,
    expected_common_dir: &Path,
    expected_git_dir: &Path,
    name: &str,
    admin: &OpenedWorktreeAdminDir,
    is_recheck: bool,
) -> Result<(PathBuf, PathBuf), String> {
    let opened_common = fs::canonicalize(opened_common_dir).map_err(|e| {
        if is_recheck {
            "worktree admin directory identity changed".to_string()
        } else {
            e.to_string()
        }
    })?;
    let exp_common = fs::canonicalize(expected_common_dir).map_err(|e| {
        if is_recheck {
            "worktree admin directory identity changed".to_string()
        } else {
            e.to_string()
        }
    })?;
    if exp_common != opened_common {
        return Err("worktree Git-directory identity changed".to_string());
    }
    let exp_common_meta = fs::symlink_metadata(&exp_common).map_err(|e| {
        if is_recheck {
            "worktree admin directory identity changed".to_string()
        } else {
            e.to_string()
        }
    })?;
    if !exp_common_meta.is_dir() || exp_common_meta.file_type().is_symlink() {
        return Err(if is_recheck {
            "worktree admin directory identity changed".to_string()
        } else {
            "worktree common directory is not a real directory".to_string()
        });
    }
    let common_id = FileIdentity {
        dev: admin.common_stat.dev,
        ino: admin.common_stat.ino,
    };
    if FileIdentity::from_metadata(&exp_common_meta) != common_id {
        return Err("worktree admin directory identity changed".to_string());
    }

    let exp_git_trimmed = strip_trailing_slashes(expected_git_dir);
    let exp_git_meta = fs::symlink_metadata(exp_git_trimmed).map_err(|e| {
        if is_recheck {
            "worktree admin directory identity changed".to_string()
        } else {
            e.to_string()
        }
    })?;
    if !exp_git_meta.is_dir() || exp_git_meta.file_type().is_symlink() {
        return Err(if is_recheck {
            "worktree admin directory identity changed".to_string()
        } else {
            "worktree admin directory is not a real directory".to_string()
        });
    }
    let exp_git = fs::canonicalize(exp_git_trimmed).map_err(|_| {
        if is_recheck {
            "worktree admin directory identity changed".to_string()
        } else {
            "worktree Git-directory identity changed".to_string()
        }
    })?;
    if exp_git != exp_common.join("worktrees").join(name) {
        return Err("worktree Git-directory identity changed".to_string());
    }
    let admin_id = FileIdentity {
        dev: admin.stat.dev,
        ino: admin.stat.ino,
    };
    if FileIdentity::from_metadata(&exp_git_meta) != admin_id {
        return Err("worktree admin directory identity changed".to_string());
    }
    Ok((exp_common, exp_git))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_worktree_removable(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    expected: &ExpectedWorktreePaths,
    expected_head: &HeadInfo,
    discard_ignored: bool,
    trees: &[crate::worktrees::WorktreeInfo],
    want_path: &Path,
    exp_clean: &Path,
) -> Result<(), String> {
    let verified_dir = open_worktree_dir_nofollow(want_path)?;
    let dir_id = FileIdentity {
        dev: verified_dir.stat.dev,
        ino: verified_dir.stat.ino,
    };
    check_expected_work_dir_binding(&expected.work_dir, want_path, dir_id, false)?;
    let verified_admin = open_unlocked_worktree_admin_dir(&opened.common_dir, name)?;
    let (exp_common, exp_git) = check_expected_admin_dir_binding(
        &opened.common_dir,
        &expected.common_dir,
        &expected.git_dir,
        name,
        &verified_admin,
        false,
    )?;
    verify_worktree_removable_inner(
        opened,
        env,
        name,
        expected_head,
        discard_ignored,
        trees,
        want_path,
        exp_clean,
        &exp_common,
        &exp_git,
        &verified_dir,
        &verified_admin,
        None,
        None,
        &RemoveWorktreeHooks::default(),
    )?;
    check_expected_work_dir_binding(&expected.work_dir, want_path, dir_id, true)?;
    let rechecked_dir = open_worktree_dir_nofollow(want_path)
        .map_err(|_| "worktree directory identity changed".to_string())?;
    if rechecked_dir.stat != verified_dir.stat
        || rechecked_dir.parent_stat != verified_dir.parent_stat
    {
        return Err("worktree directory identity changed".to_string());
    }
    let rechecked_admin = open_unlocked_worktree_admin_dir(&opened.common_dir, name)?;
    if rechecked_admin.stat != verified_admin.stat
        || rechecked_admin.worktrees_stat != verified_admin.worktrees_stat
        || rechecked_admin.common_stat != verified_admin.common_stat
    {
        return Err("worktree admin directory identity changed".to_string());
    }
    check_expected_admin_dir_binding(
        &opened.common_dir,
        &expected.common_dir,
        &expected.git_dir,
        name,
        &rechecked_admin,
        true,
    )?;
    verify_admin_gitdir_binding(&rechecked_admin.dir_fd, &exp_git, want_path)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn verify_worktree_removable_inner(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    expected_head: &HeadInfo,
    discard_ignored: bool,
    trees: &[crate::worktrees::WorktreeInfo],
    want_path: &Path,
    exp_clean: &Path,
    exp_common: &Path,
    exp_git: &Path,
    verified_dir: &OpenedDirAt,
    verified_admin: &OpenedWorktreeAdminDir,
    config_override: Option<&[ConfigRecord]>,
    expected_identity: Option<&VerifiedWorktreeIdentity>,
    hooks: &RemoveWorktreeHooks<'_>,
) -> Result<(), String> {
    let base_common = fs::canonicalize(opened.repo.common_dir())
        .map_err(|_| "worktree Git-directory identity changed".to_string())?;
    if base_common != exp_common {
        return Err("worktree Git-directory identity changed".to_string());
    }
    if let Some(exp_id) = expected_identity {
        if want_path != exp_id.checkout.canonical_path
            || verified_dir.stat != exp_id.checkout.stat
            || verified_dir.parent_stat != exp_id.checkout.parent_stat
        {
            return Err("worktree directory identity changed".to_string());
        }
        let common_id = FileIdentity {
            dev: verified_admin.common_stat.dev,
            ino: verified_admin.common_stat.ino,
        };
        if exp_common != exp_id.common_dir || common_id != exp_id.common_id {
            return Err("worktree common directory identity changed".to_string());
        }
        if exp_git != exp_id.admin.canonical_path
            || verified_admin.stat != exp_id.admin.stat
            || verified_admin.worktrees_stat != exp_id.admin.parent_stat
        {
            return Err("worktree admin directory identity changed".to_string());
        }
    }

    let pinned_open = open_pinned_linked_worktree(
        opened,
        env,
        &OpenHooks::default(),
        want_path,
        &verified_dir.dir_fd,
        exp_git,
        &verified_admin.dir_fd,
        exp_common,
        &verified_admin.common_fd,
        config_override,
    )?;
    let wt_opened = pinned_open.opened;

    match sys::fstatat_nofollow(&verified_admin.dir_fd, c"locked") {
        Ok(Some(_)) => return Err("worktree became locked".to_string()),
        Ok(None) => {}
        Err(e) => return Err(format!("inspect worktree lock file: {e}")),
    }
    verify_admin_gitdir_binding(&verified_admin.dir_fd, exp_git, want_path)?;

    let head = read_head_from_bytes(&wt_opened, &pinned_open.head_bytes)?;
    if &head != expected_head {
        return Err("worktree HEAD changed".to_string());
    }
    let head_tree_id = head_tree_id_from_head(&wt_opened, &head)?;

    if let Some(hook) = hooks.before_status {
        hook()?;
    }

    let pinned_workdir = match hooks.resolve_pinned_dir {
        Some(resolver) => {
            let candidate = resolver(verified_dir).map_err(|e| {
                format!("cannot bind worktree status audit to pinned checkout: {e}")
            })?;
            PinnedDirPath::resolve_with_candidate(
                &verified_dir.dir_fd,
                verified_dir.stat,
                candidate,
            )
            .map_err(|e| format!("cannot bind worktree status audit to pinned checkout: {e}"))?
        }
        None => PinnedDirPath::resolve(&verified_dir.dir_fd, verified_dir.stat)
            .map_err(|e| format!("cannot bind worktree status audit to pinned checkout: {e}"))?,
    };

    let (changes, audit) = status_and_index_audit_inner(
        &wt_opened,
        !discard_ignored,
        None,
        UntrackedScan::Mandatory,
        Some(PinnedStatusInputs {
            work_dir_fd: verified_dir.dir_fd.as_fd(),
            pinned_work_dir: pinned_workdir.path(),
            display_work_dir: want_path,
            admin_dir_fd: verified_admin.dir_fd.as_fd(),
            head_tree_id,
        }),
    )?;
    drop(pinned_workdir);

    if audit.has_assume_valid {
        if let Some(ref path) = audit.assume_valid_path {
            return Err(format!(
                "cannot verify worktree with assume-unchanged index entry {path:?}"
            ));
        }
        return Err("worktree has assume-unchanged index entries".to_string());
    }
    if audit.has_skip_worktree {
        return Err("index has skip-worktree entries".to_string());
    }
    if audit.has_gitlink {
        return Err("checkout contains a submodule".to_string());
    }
    if !changes.is_empty() {
        return Err(format!(
            "worktree is dirty: {}; preserve local changes before cleanup",
            describe_changes(&changes)
        ));
    }
    if audit.has_conflicts {
        return Err(
            "worktree is dirty: unresolved conflicts; preserve local changes before cleanup"
                .to_string(),
        );
    }
    require_idle_at(&verified_admin.dir_fd, want_path, None)?;

    for tree in trees {
        if tree.name == name {
            continue;
        }
        let tree_clean = lexically_clean(&tree.path);
        let tree_canon = fs::canonicalize(&tree.path).unwrap_or_else(|_| tree_clean.clone());
        if tree_canon.starts_with(want_path) || tree_clean.starts_with(exp_clean) {
            return Err("checkout contains another registered worktree".to_string());
        }
    }
    if let Some(primary_wd) = crate::worktrees::primary_worktree_path(opened) {
        let primary_clean = lexically_clean(&primary_wd);
        let primary_canon = fs::canonicalize(&primary_wd).unwrap_or_else(|_| primary_clean.clone());
        if primary_canon != want_path
            && (primary_canon.starts_with(want_path) || primary_clean.starts_with(exp_clean))
        {
            return Err("checkout contains another registered worktree".to_string());
        }
    }
    verify_dir_traversable(&verified_dir.dir_fd, want_path)?;
    check_no_nested_git_repos_from_fd(&verified_dir.dir_fd, want_path, true)?;
    Ok(())
}

/// Fail-closed linked worktree removal with pre-delete safety checks: refuses locked, invalid, symlinked, dirty,
/// ignored (unless `discard_ignored`), flagged (`ASSUME_VALID`/`SKIP_WORKTREE`),
/// gitlink/submodule, nested `.git` repository, nested registered worktree,
/// cwd-inside-checkout, mid-operation, or moved checkouts.
pub fn remove_worktree_with_cwd(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    expected: &ExpectedWorktreePaths,
    expected_head: &HeadInfo,
    discard_ignored: bool,
    cwd: Option<&Path>,
) -> Result<(), String> {
    remove_worktree_with_cwd_and_config(
        opened,
        env,
        name,
        expected,
        expected_head,
        discard_ignored,
        cwd,
        None,
        None,
    )
}

struct OpenedWorktreeAdminDir {
    common_fd: OwnedFd,
    common_stat: EntryStat,
    worktrees_stat: EntryStat,
    worktrees_fd: OwnedFd,
    c_name: CString,
    dir_fd: OwnedFd,
    stat: EntryStat,
}

fn open_unlocked_worktree_admin_dir(
    common_dir: &Path,
    name: &str,
) -> Result<OpenedWorktreeAdminDir, String> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err("worktree admin directory name is invalid".to_string());
    }
    let c_name = CString::new(name.as_bytes())
        .map_err(|_| "worktree admin directory name contains NUL".to_string())?;
    let common_file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK)
        .open(common_dir)
        .map_err(|e| format!("inspect worktree admin directory: {e}"))?;
    let common_fd = OwnedFd::from(common_file);
    let common_stat = match sys::fstatat_stat_nofollow(&common_fd, c".") {
        Ok(Some(stat)) if stat.kind == EntryKind::Dir => stat,
        Ok(_) => return Err("worktree common directory is not a real directory".to_string()),
        Err(e) => return Err(format!("inspect worktree common directory: {e}")),
    };
    let worktrees_fd = sys::openat_dir_nofollow(&common_fd, c"worktrees").map_err(|e| {
        if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            "worktrees admin directory is not a real directory".to_string()
        } else {
            format!("inspect worktrees admin directory: {e}")
        }
    })?;
    let worktrees_stat = match sys::fstatat_stat_nofollow(&worktrees_fd, c".") {
        Ok(Some(stat)) if stat.kind == EntryKind::Dir => stat,
        Ok(_) => return Err("worktrees admin directory is not a real directory".to_string()),
        Err(e) => return Err(format!("inspect worktrees admin directory: {e}")),
    };
    if sys::fstatat_stat_nofollow(&common_fd, c"worktrees")
        .map_err(|e| format!("inspect worktrees admin directory: {e}"))?
        != Some(worktrees_stat)
    {
        return Err("worktrees admin directory identity changed".to_string());
    }
    let dir_fd = sys::openat_dir_nofollow(&worktrees_fd, &c_name).map_err(|e| {
        if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            "worktree admin directory is not a real directory".to_string()
        } else {
            format!("inspect worktree admin directory: {e}")
        }
    })?;
    match sys::fstatat_nofollow(&dir_fd, c"locked") {
        Ok(Some(_)) => return Err("worktree became locked".to_string()),
        Ok(None) => {}
        Err(e) => return Err(format!("inspect worktree lock file: {e}")),
    }
    let stat = match sys::fstatat_stat_nofollow(&dir_fd, c".") {
        Ok(Some(stat)) if stat.kind == EntryKind::Dir => stat,
        Ok(_) => return Err("worktree admin directory is not a real directory".to_string()),
        Err(e) => return Err(format!("inspect worktree admin directory: {e}")),
    };
    if sys::fstatat_stat_nofollow(&worktrees_fd, &c_name)
        .map_err(|e| format!("inspect worktree admin directory: {e}"))?
        != Some(stat)
    {
        return Err("worktree admin directory identity changed".to_string());
    }
    Ok(OpenedWorktreeAdminDir {
        common_fd,
        common_stat,
        worktrees_stat,
        worktrees_fd,
        c_name,
        dir_fd,
        stat,
    })
}

/// Remove an ephemeral worktree admin registration newly created by the caller
/// ONLY if it is still unlocked and its directory chain and file identities
/// still match `created`. Shares the exact `open_unlocked_worktree_admin_dir`
/// + `remove_dir_all_at` boundary with `remove_worktree_with_cwd_and_config`.
pub(crate) fn remove_created_worktree_admin(created: &CreatedWorktreeAdmin) -> Result<(), String> {
    let wt_admin = open_unlocked_worktree_admin_dir(&created.common_dir, &created.name)?;
    let common_id = FileIdentity {
        dev: wt_admin.common_stat.dev,
        ino: wt_admin.common_stat.ino,
    };
    if common_id != created.common_id {
        return Err("worktree common directory identity changed".to_string());
    }
    let worktrees_id = FileIdentity {
        dev: wt_admin.worktrees_stat.dev,
        ino: wt_admin.worktrees_stat.ino,
    };
    if worktrees_id != created.worktrees_id {
        return Err("worktrees admin directory identity changed".to_string());
    }
    let admin_id = FileIdentity {
        dev: wt_admin.stat.dev,
        ino: wt_admin.stat.ino,
    };
    if admin_id != created.admin_id {
        return Err("worktree admin directory identity changed".to_string());
    }

    match (&created.gitdir_file_id, &created.expected_gitdir_line) {
        (Some(expected_id), Some(expected_bytes)) => {
            let (raw_bytes, meta) =
                read_bounded_regular_file_at(&wt_admin.dir_fd, c"gitdir", MAX_COMMONDIR_BYTES)
                    .map_err(|_| "worktree registration path changed".to_string())?;
            if FileIdentity::from_metadata(&meta) != *expected_id || raw_bytes != *expected_bytes {
                return Err("worktree registration path changed".to_string());
            }
        }
        (None, None) => {
            if sys::fstatat_nofollow(&wt_admin.dir_fd, c"gitdir")
                .map_err(|e| format!("inspect worktree gitdir file: {e}"))?
                .is_some()
            {
                return Err("worktree registration path changed".to_string());
            }
        }
        _ => return Err("incomplete worktree registration identity evidence".to_string()),
    }

    match created.head_file_id {
        Some(expected_id) => match sys::fstatat_stat_nofollow(&wt_admin.dir_fd, c"HEAD") {
            Ok(Some(st))
                if st.kind == EntryKind::File
                    && st.dev == expected_id.dev
                    && st.ino == expected_id.ino => {}
            Ok(_) => return Err("worktree HEAD identity changed".to_string()),
            Err(e) => return Err(format!("inspect worktree HEAD file: {e}")),
        },
        None => {
            if sys::fstatat_nofollow(&wt_admin.dir_fd, c"HEAD")
                .map_err(|e| format!("inspect worktree HEAD file: {e}"))?
                .is_some()
            {
                return Err("worktree HEAD identity changed".to_string());
            }
        }
    }

    remove_dir_all_at(
        &wt_admin.worktrees_fd,
        &wt_admin.c_name,
        wt_admin.dir_fd,
        wt_admin.stat,
        "worktree admin directory identity changed",
    )
    .map_err(|e| format!("remove worktree admin directory: {e}"))
}

fn verify_admin_gitdir_binding(
    admin_dir_fd: &impl AsFd,
    admin_dir_path: &Path,
    want_path: &Path,
) -> Result<(), String> {
    let (raw_bytes, _) = read_bounded_regular_file_at(admin_dir_fd, c"gitdir", MAX_COMMONDIR_BYTES)
        .map_err(|_| "worktree registration path changed".to_string())?;
    let mut trimmed = raw_bytes.as_slice();
    while let Some((&last, rest)) = trimmed.split_last() {
        if last == b'\r' || last == b'\n' {
            trimmed = rest;
        } else {
            break;
        }
    }
    if trimmed.is_empty()
        || trimmed.contains(&0)
        || trimmed.contains(&b'\n')
        || trimmed.contains(&b'\r')
    {
        return Err("worktree registration path changed".to_string());
    }
    let raw_path = Path::new(OsStr::from_bytes(trimmed));
    let dot_git = if raw_path.is_absolute() {
        lexically_clean(raw_path)
    } else {
        lexically_clean(&admin_dir_path.join(raw_path))
    };
    if dot_git.file_name() != Some(OsStr::new(".git")) {
        return Err("worktree registration path changed".to_string());
    }
    let Some(checkout_path) = dot_git.parent() else {
        return Err("worktree registration path changed".to_string());
    };
    let actual_path = fs::canonicalize(checkout_path)
        .map_err(|_| "worktree registration path changed".to_string())?;
    if actual_path != want_path {
        return Err("worktree registration path changed".to_string());
    }
    Ok(())
}

type ResolvePinnedDirFn<'a> = &'a dyn Fn(&OpenedDirAt) -> Result<PathBuf, String>;

fn verify_expected_admin_identity(
    wt_admin: &OpenedWorktreeAdminDir,
    expected: &VerifiedWorktreeIdentity,
) -> Result<(), String> {
    let common_id = FileIdentity {
        dev: wt_admin.common_stat.dev,
        ino: wt_admin.common_stat.ino,
    };
    if common_id != expected.common_id {
        return Err("worktree common directory identity changed".to_string());
    }
    if wt_admin.worktrees_stat != expected.admin.parent_stat {
        return Err("worktrees admin directory identity changed".to_string());
    }
    if wt_admin.stat != expected.admin.stat {
        return Err("worktree admin directory identity changed".to_string());
    }
    let canon_admin = open_dir_nofollow_from_root(&expected.admin.canonical_path)
        .map_err(|_| "worktree admin directory identity changed".to_string())?;
    if canon_admin.stat != expected.admin.stat
        || canon_admin.parent_stat != expected.admin.parent_stat
    {
        return Err("worktree admin directory identity changed".to_string());
    }
    Ok(())
}

fn verify_opened_repo_matches_worktree_identity(
    opened: &OpenedRepository,
    expected: &VerifiedWorktreeIdentity,
) -> Result<(), String> {
    let checkout_id = FileIdentity {
        dev: expected.checkout.stat.dev,
        ino: expected.checkout.stat.ino,
    };
    let admin_id = FileIdentity {
        dev: expected.admin.stat.dev,
        ino: expected.admin.stat.ino,
    };
    if opened.work_dir.as_deref() != Some(expected.checkout.canonical_path.as_path()) {
        return Err("worktree directory identity changed".to_string());
    }
    if opened.git_dir != expected.admin.canonical_path {
        return Err("worktree admin directory identity changed".to_string());
    }
    if opened.common_dir != expected.common_dir {
        return Err("worktree common directory identity changed".to_string());
    }

    let repo_wd = opened
        .repo
        .workdir()
        .ok_or_else(|| "worktree directory identity changed".to_string())?;
    let repo_wd_canon =
        fs::canonicalize(repo_wd).map_err(|_| "worktree directory identity changed".to_string())?;
    let repo_wd_meta = fs::symlink_metadata(&repo_wd_canon)
        .map_err(|_| "worktree directory identity changed".to_string())?;
    if repo_wd_canon != expected.checkout.canonical_path
        || !repo_wd_meta.is_dir()
        || repo_wd_meta.file_type().is_symlink()
        || FileIdentity::from_metadata(&repo_wd_meta) != checkout_id
    {
        return Err("worktree directory identity changed".to_string());
    }

    let repo_git_canon = fs::canonicalize(opened.repo.git_dir())
        .map_err(|_| "worktree admin directory identity changed".to_string())?;
    let repo_git_meta = fs::symlink_metadata(&repo_git_canon)
        .map_err(|_| "worktree admin directory identity changed".to_string())?;
    if repo_git_canon != expected.admin.canonical_path
        || !repo_git_meta.is_dir()
        || repo_git_meta.file_type().is_symlink()
        || FileIdentity::from_metadata(&repo_git_meta) != admin_id
    {
        return Err("worktree admin directory identity changed".to_string());
    }

    let repo_common_canon = fs::canonicalize(opened.repo.common_dir())
        .map_err(|_| "worktree common directory identity changed".to_string())?;
    let repo_common_meta = fs::symlink_metadata(&repo_common_canon)
        .map_err(|_| "worktree common directory identity changed".to_string())?;
    if repo_common_canon != expected.common_dir
        || !repo_common_meta.is_dir()
        || repo_common_meta.file_type().is_symlink()
        || FileIdentity::from_metadata(&repo_common_meta) != expected.common_id
    {
        return Err("worktree common directory identity changed".to_string());
    }
    Ok(())
}

fn verify_checkout_dot_git_binding(
    checkout_dir_fd: &impl AsFd,
    checkout_canon: &Path,
    expected_admin_canon: &Path,
) -> Result<(), String> {
    let (raw_bytes, _) =
        read_bounded_regular_file_at(checkout_dir_fd, c".git", MAX_COMMONDIR_BYTES)
            .map_err(|_| "worktree registration path changed".to_string())?;
    let mut trimmed = raw_bytes.as_slice();
    while let Some((&last, rest)) = trimmed.split_last() {
        if last == b'\r' || last == b'\n' {
            trimmed = rest;
        } else {
            break;
        }
    }
    let Some(rest) = trimmed.strip_prefix(b"gitdir:") else {
        return Err("worktree registration path changed".to_string());
    };
    let target = rest.trim_ascii();
    if target.is_empty()
        || target.contains(&0)
        || target.contains(&b'\n')
        || target.contains(&b'\r')
    {
        return Err("worktree registration path changed".to_string());
    }
    let raw_target = Path::new(OsStr::from_bytes(target));
    let resolved = if raw_target.is_absolute() {
        lexically_clean(raw_target)
    } else {
        lexically_clean(&checkout_canon.join(raw_target))
    };
    let actual_admin = fs::canonicalize(&resolved)
        .map_err(|_| "worktree admin directory identity changed".to_string())?;
    if actual_admin != expected_admin_canon {
        return Err("worktree admin directory identity changed".to_string());
    }
    Ok(())
}

fn pin_and_verify_live_worktree_identity(
    work_dir: &Path,
    name: &str,
    expected: &VerifiedWorktreeIdentity,
) -> Result<(OpenedDirAt, OpenedWorktreeAdminDir), String> {
    let checkout_pin = open_worktree_dir_nofollow(&expected.checkout.canonical_path)
        .map_err(|_| "worktree directory identity changed".to_string())?;
    if checkout_pin.stat != expected.checkout.stat
        || checkout_pin.parent_stat != expected.checkout.parent_stat
    {
        return Err("worktree directory identity changed".to_string());
    }
    let checkout_id = FileIdentity {
        dev: expected.checkout.stat.dev,
        ino: expected.checkout.stat.ino,
    };
    check_expected_work_dir_binding(
        work_dir,
        &expected.checkout.canonical_path,
        checkout_id,
        true,
    )?;
    verify_checkout_dot_git_binding(
        &checkout_pin.dir_fd,
        &expected.checkout.canonical_path,
        &expected.admin.canonical_path,
    )?;

    let admin_pin = open_unlocked_worktree_admin_dir(&expected.common_dir, name)?;
    verify_expected_admin_identity(&admin_pin, expected)?;
    verify_admin_gitdir_binding(
        &admin_pin.dir_fd,
        &expected.admin.canonical_path,
        &expected.checkout.canonical_path,
    )?;
    Ok((checkout_pin, admin_pin))
}

/// Verify that `opened` and the live filesystem bindings for `work_dir` and
/// `<common_dir>/worktrees/<name>` still match `expected`.
pub(crate) fn verify_live_worktree_identity(
    work_dir: &Path,
    name: &str,
    expected: &VerifiedWorktreeIdentity,
    opened: &OpenedRepository,
) -> Result<(), String> {
    verify_opened_repo_matches_worktree_identity(opened, expected)?;
    let _pins = pin_and_verify_live_worktree_identity(work_dir, name, expected)?;
    Ok(())
}

/// Open a newly created scratch worktree with a frozen configuration override
/// while pinning and enforcing both its checkout and admin directory identities
/// before and after opening. Rejects any changed identity before mutation.
pub(crate) fn open_verified_worktree_with_config_override(
    work_dir: &Path,
    name: &str,
    expected: &VerifiedWorktreeIdentity,
    env: &DiscoveryEnv,
    hooks: &OpenHooks<'_>,
    config_override: &[ConfigRecord],
) -> Result<OpenedRepository, String> {
    let (_pre_checkout_pin, _pre_admin_pin) =
        pin_and_verify_live_worktree_identity(work_dir, name, expected)?;

    let opened = open_fail_closed_with_config_override(work_dir, env, hooks, config_override)?;
    verify_live_worktree_identity(work_dir, name, expected, &opened)?;
    Ok(opened)
}

#[derive(Default)]
struct RemoveWorktreeHooks<'a> {
    before_audit: Option<&'a dyn Fn() -> Result<(), String>>,
    before_status: Option<&'a dyn Fn() -> Result<(), String>>,
    resolve_pinned_dir: Option<ResolvePinnedDirFn<'a>>,
    before_remove: Option<&'a dyn Fn() -> Result<(), String>>,
}

#[allow(clippy::too_many_arguments)]
fn remove_worktree_with_cwd_and_config(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    expected: &ExpectedWorktreePaths,
    expected_head: &HeadInfo,
    discard_ignored: bool,
    cwd: Option<&Path>,
    config_override: Option<&[ConfigRecord]>,
    expected_identity: Option<&VerifiedWorktreeIdentity>,
) -> Result<(), String> {
    remove_worktree_with_cwd_and_config_with_hooks(
        opened,
        env,
        name,
        expected,
        expected_head,
        discard_ignored,
        cwd,
        config_override,
        expected_identity,
        &RemoveWorktreeHooks::default(),
    )
}

#[allow(clippy::too_many_arguments)]
fn remove_worktree_with_cwd_and_config_with_hooks(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    name: &str,
    expected: &ExpectedWorktreePaths,
    expected_head: &HeadInfo,
    discard_ignored: bool,
    cwd: Option<&Path>,
    config_override: Option<&[ConfigRecord]>,
    expected_identity: Option<&VerifiedWorktreeIdentity>,
    hooks: &RemoveWorktreeHooks<'_>,
) -> Result<(), String> {
    let trees = list_worktrees(opened)?;
    let wt = trees
        .iter()
        .find(|t| t.name == name)
        .ok_or_else(|| "worktree registration disappeared".to_string())?;
    if wt.locked || wt.invalid_reason.is_some() {
        return Err(format!(
            "worktree is locked or invalid: {}",
            wt.path.display()
        ));
    }
    let actual_path = fs::canonicalize(&wt.path).map_err(|e| e.to_string())?;
    let want_path = fs::canonicalize(&expected.work_dir).map_err(|e| e.to_string())?;
    if actual_path != want_path {
        return Err("worktree registration path changed".to_string());
    }
    if let Some(exp_id) = expected_identity {
        if want_path != exp_id.checkout.canonical_path {
            return Err("worktree directory identity changed".to_string());
        }
    }

    let exp_clean = lexically_clean(&expected.work_dir);
    let fallback_cwd = if cwd.is_none() {
        std::env::current_dir().ok()
    } else {
        None
    };
    if let Some(caller_cwd) = cwd.or(fallback_cwd.as_deref()) {
        let caller_clean = lexically_clean(caller_cwd);
        let caller_canon = fs::canonicalize(caller_cwd).unwrap_or_else(|_| caller_clean.clone());
        if caller_canon.starts_with(&want_path) || caller_clean.starts_with(&exp_clean) {
            return Err(
                "current directory is inside this checkout; run `tasks cleanup` elsewhere"
                    .to_string(),
            );
        }
    }

    let initial_dir = open_worktree_dir_nofollow(&want_path)?;
    let dir_id = FileIdentity {
        dev: initial_dir.stat.dev,
        ino: initial_dir.stat.ino,
    };
    check_expected_work_dir_binding(&expected.work_dir, &want_path, dir_id, false)?;
    if let Some(exp_id) = expected_identity {
        if initial_dir.stat != exp_id.checkout.stat
            || initial_dir.parent_stat != exp_id.checkout.parent_stat
        {
            return Err("worktree directory identity changed".to_string());
        }
        let exp_git_canon = fs::canonicalize(&expected.git_dir)
            .map_err(|_| "worktree admin directory identity changed".to_string())?;
        if exp_git_canon != exp_id.admin.canonical_path {
            return Err("worktree admin directory identity changed".to_string());
        }
    }

    let initial_admin = open_unlocked_worktree_admin_dir(&opened.common_dir, name)?;
    if let Some(exp_id) = expected_identity {
        verify_expected_admin_identity(&initial_admin, exp_id)?;
    }
    let (exp_common, exp_git) = check_expected_admin_dir_binding(
        &opened.common_dir,
        &expected.common_dir,
        &expected.git_dir,
        name,
        &initial_admin,
        false,
    )?;

    if let Some(hook) = hooks.before_audit {
        hook()?;
    }

    verify_worktree_removable_inner(
        opened,
        env,
        name,
        expected_head,
        discard_ignored,
        &trees,
        &want_path,
        &exp_clean,
        &exp_common,
        &exp_git,
        &initial_dir,
        &initial_admin,
        config_override,
        expected_identity,
        hooks,
    )?;

    if let Some(hook) = hooks.before_remove {
        hook()?;
    }

    check_expected_work_dir_binding(&expected.work_dir, &want_path, dir_id, true)?;

    let rechecked_dir = open_worktree_dir_nofollow(&want_path)
        .map_err(|_| "worktree directory identity changed".to_string())?;
    if rechecked_dir.stat != initial_dir.stat
        || rechecked_dir.parent_stat != initial_dir.parent_stat
    {
        return Err("worktree directory identity changed".to_string());
    }

    let wt_admin = open_unlocked_worktree_admin_dir(&opened.common_dir, name)?;
    if wt_admin.stat != initial_admin.stat
        || wt_admin.worktrees_stat != initial_admin.worktrees_stat
        || wt_admin.common_stat != initial_admin.common_stat
    {
        return Err("worktree admin directory identity changed".to_string());
    }
    if let Some(exp_id) = expected_identity {
        verify_expected_admin_identity(&wt_admin, exp_id)?;
    }
    check_expected_admin_dir_binding(
        &opened.common_dir,
        &expected.common_dir,
        &expected.git_dir,
        name,
        &wt_admin,
        true,
    )?;
    verify_admin_gitdir_binding(&wt_admin.dir_fd, &exp_git, &want_path)?;

    drop(initial_admin);
    drop(initial_dir);
    remove_dir_all_at(
        &rechecked_dir.parent_fd,
        &rechecked_dir.name,
        rechecked_dir.dir_fd,
        rechecked_dir.stat,
        "worktree directory identity changed",
    )
    .map_err(|e| format!("remove worktree directory: {e}"))?;
    remove_dir_all_at(
        &wt_admin.worktrees_fd,
        &wt_admin.c_name,
        wt_admin.dir_fd,
        wt_admin.stat,
        "worktree admin directory identity changed",
    )
    .map_err(|e| format!("remove worktree admin directory: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::open_fail_closed;
    use std::os::unix::fs::symlink;

    #[test]
    fn open_dir_checked_enforces_dir_nofollow_and_rejects_interior_nul() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real_dir = tmp.path().join("real");
        fs::create_dir(&real_dir).unwrap();
        let link_dir = tmp.path().join("link");
        symlink(&real_dir, &link_dir).unwrap();
        let file = tmp.path().join("file.txt");
        fs::write(&file, b"hi").unwrap();
        let fifo = tmp.path().join("pipe.fifo");
        crate::test_common::make_fifo(&fifo);

        let root_fd = open_dir_checked(tmp.path(), false).unwrap();
        let _real_fd = open_dir_checked(&real_dir, true).unwrap();
        let _link_fd = open_dir_checked(&link_dir, false).unwrap();
        assert!(open_dir_checked(&link_dir, true).is_err());
        assert!(open_dir_checked(&file, false).is_err());
        assert!(open_dir_checked(&fifo, false).is_err());

        let _at_real_fd = openat_dir_checked(&root_fd, c"real", &real_dir).unwrap();
        assert!(openat_dir_checked(&root_fd, c"link", &link_dir).is_err());
        assert!(openat_dir_checked(&root_fd, c"file.txt", &file).is_err());
        assert!(openat_dir_checked(&root_fd, c"pipe.fifo", &fifo).is_err());

        let nul_dir = PathBuf::from(format!("{}\0ignored", real_dir.display()));
        assert!(open_dir_checked(&nul_dir, false).is_err());
        assert!(open_dir_checked(&nul_dir, true).is_err());
    }

    #[test]
    fn open_dir_checked_and_openat_reject_unreadable_and_noexec_dirs() {
        if crate::test_common::skip_if_root(
            "open_dir_checked_and_openat_reject_unreadable_and_noexec_dirs",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let mut perms = crate::test_common::PermissionsGuard::new();
        let root_fd = open_dir_checked(tmp.path(), false).unwrap();

        for (name, c_name, mode) in [
            ("mode_000", c"mode_000", 0o000),
            ("mode_444", c"mode_444", 0o444),
            ("mode_111", c"mode_111", 0o111),
        ] {
            let dir = tmp.path().join(name);
            fs::create_dir(&dir).unwrap();
            perms.set_mode(&dir, mode, 0o755);

            let err_path = open_dir_checked(&dir, true).unwrap_err();
            let err_at = openat_dir_checked(&root_fd, c_name, &dir).unwrap_err();

            perms.restore_now(&dir);

            assert!(
                err_path.contains("inspect worktree directories"),
                "expected inspect error for mode {mode:o}, got: {err_path}"
            );
            assert!(
                err_at.contains("inspect worktree directories"),
                "expected openat inspect error for mode {mode:o}, got: {err_at}"
            );
        }
    }

    #[test]
    fn readable_dir_walk_stays_anchored_to_opened_fd_after_path_swap() {
        use crate::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};

        if crate::test_common::skip_if_root(
            "readable_dir_walk_stays_anchored_to_opened_fd_after_path_swap",
        ) {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let mut perms = crate::test_common::PermissionsGuard::new();
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let run = |args: &[&str]| {
            crate::test_git::run_git(&repo, args);
        };
        run(&["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "init"]);

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let index = opened.repo.open_index().unwrap();
        let mut excludes = build_excludes_stack(
            &opened.repo,
            &opened.info_rules,
            &index,
            None,
            gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
        )
        .unwrap();

        let real_root = tmp.path().join("walk-root");
        fs::create_dir_all(real_root.join("sub")).unwrap();
        let trap_root = tmp.path().join("trap-root");
        let trap_locked = trap_root.join("locked");
        fs::create_dir_all(&trap_locked).unwrap();
        perms.set_mode(&trap_locked, 0o000, 0o755);

        // Open the real root FD, then swap the filesystem path to a symlink
        // pointing at `trap_root` (which contains a chmod 000 directory).
        let root_fd = open_dir_checked(&real_root, false).unwrap();
        let moved_root = tmp.path().join("moved-root");
        fs::rename(&real_root, &moved_root).unwrap();
        symlink(&trap_root, &real_root).unwrap();

        let tracked_dirs = HashSet::new();
        let tracked_dirs_ci = HashSet::new();
        let mut visited = HashSet::new();
        let mut walk = ReadableDirWalk {
            root: &real_root,
            tracked_dirs: &tracked_dirs,
            tracked_dirs_ci: &tracked_dirs_ci,
            excludes: &mut excludes,
            objects: &opened.repo.objects,
            include_ignored: true,
            visited: &mut visited,
        };
        let res = walk.visit(Path::new(""), &root_fd);

        perms.restore_now(&trap_locked);

        res.expect("walk must stay anchored to opened root_fd and ignore swapped path");
        assert!(visited.contains(Path::new("")));
        assert!(visited.contains(Path::new("sub")));
        assert!(!visited.contains(Path::new("locked")));
    }

    #[test]
    fn resolve_commit_peels_tags_and_rejects_nul_missing_and_non_commits() {
        use crate::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        let run =
            |args: &[&str]| -> String { crate::test_git::run_git(&repo, args).trim().to_owned() };
        run(&["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "initial"]);
        let head_hex = run(&["rev-parse", "HEAD"]);
        let tree_hex = run(&["rev-parse", "HEAD^{tree}"]);
        run(&["tag", "-a", "v1", "-m", "release v1"]);

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let head_oid = gix::ObjectId::from_hex(head_hex.as_bytes()).unwrap();

        assert_eq!(resolve_commit(&opened, "HEAD").unwrap(), head_oid);
        assert_eq!(
            resolve_commit(&opened, "refs/heads/main").unwrap(),
            head_oid
        );
        assert_eq!(resolve_commit(&opened, "refs/tags/v1").unwrap(), head_oid);

        assert_eq!(
            resolve_commit(&opened, "HEAD\0bad").unwrap_err(),
            "revision contains NUL"
        );
        assert!(
            resolve_commit(&opened, "refs/heads/no-such-branch")
                .unwrap_err()
                .contains("resolve commit")
        );
        assert!(
            resolve_commit(&opened, &tree_hex)
                .unwrap_err()
                .contains("peel commit")
        );
    }

    #[test]
    fn literal_path_matcher_matches_exact_and_slash_delimited_ancestors() {
        let matcher = LiteralPathMatcher::new(&["dir", "a/b", "tasks/TASKS-1\u{2215}x.md"]);

        assert!(matcher.matches("dir"));
        assert!(matcher.matches("dir/"));
        assert!(matcher.matches("dir/file.txt"));
        assert!(matcher.matches("dir/sub/file.txt"));
        assert!(matcher.matches("a/b"));
        assert!(matcher.matches("a/b/c.txt"));
        assert!(matcher.matches("tasks/TASKS-1\u{2215}x.md"));

        assert!(!matcher.matches("dir2"));
        assert!(!matcher.matches("dir2/file.txt"));
        assert!(!matcher.matches("dir-extra/file.txt"));
        assert!(!matcher.matches("a"));
        assert!(!matcher.matches("a/bc"));
        assert!(!matcher.matches("a/bc/d.txt"));
        assert!(!matcher.matches(""));

        assert!(!matcher.has_strict_ancestor("dir"));
        assert!(matcher.has_strict_ancestor("dir/file.txt"));
        assert!(matcher.has_strict_ancestor("dir/"));
        assert!(!matcher.has_strict_ancestor("dir-extra/file.txt"));
        assert!(!matcher.has_strict_ancestor("a/b"));
        assert!(matcher.has_strict_ancestor("a/b/c.txt"));
    }

    #[test]
    fn stat_matches_index_entry_checks_stat_identity_and_racy_git_window() {
        let tmp = tempfile::TempDir::new().unwrap();
        let file = tmp.path().join("sample.txt");
        fs::write(&file, b"hello\n").unwrap();
        let meta = fs::symlink_metadata(&file).unwrap();

        let exact = gix::index::entry::Stat {
            mtime: gix::index::entry::stat::Time {
                secs: meta.mtime() as u32,
                nsecs: meta.mtime_nsec() as u32,
            },
            ctime: gix::index::entry::stat::Time {
                secs: meta.ctime() as u32,
                nsecs: meta.ctime_nsec() as u32,
            },
            dev: meta.dev() as u32,
            ino: meta.ino() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            size: meta.len() as u32,
        };
        let fresh_index_ts = meta.ctime().max(meta.mtime()) + 1;
        assert!(stat_matches_index_entry(&meta, &exact, fresh_index_ts));

        let mut diff_mtime_s = exact;
        diff_mtime_s.mtime.secs = diff_mtime_s.mtime.secs.wrapping_add(1);
        assert!(!stat_matches_index_entry(
            &meta,
            &diff_mtime_s,
            fresh_index_ts + 2
        ));

        let mut diff_mtime_ns = exact;
        diff_mtime_ns.mtime.nsecs = diff_mtime_ns.mtime.nsecs.wrapping_add(1);
        assert!(!stat_matches_index_entry(
            &meta,
            &diff_mtime_ns,
            fresh_index_ts
        ));

        let mut diff_ctime_s = exact;
        diff_ctime_s.ctime.secs = diff_ctime_s.ctime.secs.wrapping_add(1);
        assert!(!stat_matches_index_entry(
            &meta,
            &diff_ctime_s,
            fresh_index_ts + 2
        ));

        let mut diff_ctime_ns = exact;
        diff_ctime_ns.ctime.nsecs = diff_ctime_ns.ctime.nsecs.wrapping_add(1);
        assert!(!stat_matches_index_entry(
            &meta,
            &diff_ctime_ns,
            fresh_index_ts
        ));

        let mut diff_size = exact;
        diff_size.size = diff_size.size.wrapping_add(1);
        assert!(!stat_matches_index_entry(&meta, &diff_size, fresh_index_ts));

        let mut diff_dev = exact;
        diff_dev.dev = diff_dev.dev.wrapping_add(1);
        assert!(!stat_matches_index_entry(&meta, &diff_dev, fresh_index_ts));

        let mut diff_ino = exact;
        diff_ino.ino = diff_ino.ino.wrapping_add(1);
        assert!(!stat_matches_index_entry(&meta, &diff_ino, fresh_index_ts));

        let mut diff_uid = exact;
        diff_uid.uid = diff_uid.uid.wrapping_add(1);
        assert!(!stat_matches_index_entry(&meta, &diff_uid, fresh_index_ts));

        let mut diff_gid = exact;
        diff_gid.gid = diff_gid.gid.wrapping_add(1);
        assert!(!stat_matches_index_entry(&meta, &diff_gid, fresh_index_ts));

        // Racy-git window: ctime/mtime at or after index timestamp must fall back to open.
        assert!(!stat_matches_index_entry(&meta, &exact, meta.ctime()));
        assert!(!stat_matches_index_entry(&meta, &exact, meta.ctime() - 1));
        assert!(!stat_matches_index_entry(&meta, &exact, meta.mtime()));
        assert!(!stat_matches_index_entry(&meta, &exact, 0));
        assert!(!stat_matches_index_entry(&meta, &exact, -1));

        // Zeroed stat (e.g. written without lstat metadata) never skips open check.
        assert!(!stat_matches_index_entry(
            &meta,
            &gix::index::entry::Stat::default(),
            fresh_index_ts,
        ));
    }

    #[test]
    fn check_no_nested_git_repos_rejects_dot_git_case_variants() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();
        fs::write(root.join(".git"), "gitdir: /somewhere\n").unwrap();
        fs::create_dir_all(root.join("sub/.github")).unwrap();
        fs::write(root.join("sub/.gitignore"), "*.log\n").unwrap();

        check_no_nested_git_repos(&root).unwrap();

        let nested_dir = root.join("sub/upper");
        fs::create_dir_all(nested_dir.join(".GIT")).unwrap();
        let err = check_no_nested_git_repos(&root).unwrap_err();
        assert!(
            err.contains("nested Git repository at") && err.contains("upper"),
            "expected nested Git repository error for .GIT directory, got: {err}"
        );
        fs::remove_dir_all(&nested_dir).unwrap();

        let nested_file = root.join("sub/mixed");
        fs::create_dir_all(&nested_file).unwrap();
        fs::write(nested_file.join(".Git"), "gitdir: /elsewhere\n").unwrap();
        let err = check_no_nested_git_repos(&root).unwrap_err();
        assert!(
            err.contains("nested Git repository at") && err.contains("mixed"),
            "expected nested Git repository error for .Git file, got: {err}"
        );
    }

    #[test]
    fn check_no_nested_git_repos_handles_symlinks_fifos_and_unreadable_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join(".git"), "gitdir: /somewhere\n").unwrap();

        // Symlinked root itself must fail closed via O_NOFOLLOW.
        let root_link = tmp.path().join("wt-link");
        symlink(&root, &root_link).unwrap();
        let link_err = check_no_nested_git_repos(&root_link).unwrap_err();
        assert!(
            link_err.contains("inspect worktree directories"),
            "expected symlinked root error, got: {link_err}"
        );

        // Symlinked subdirectory pointing to an external Git repo must not be followed.
        let outside_repo = tmp.path().join("outside-repo");
        fs::create_dir_all(outside_repo.join(".git")).unwrap();
        symlink(&outside_repo, root.join("sub/link-to-repo")).unwrap();

        // Dangling non-.git symlink and FIFO must be skipped without error or blocking.
        symlink(tmp.path().join("does-not-exist"), root.join("sub/dangling")).unwrap();
        crate::test_common::make_fifo(&root.join("sub/pipe.fifo"));

        check_no_nested_git_repos(&root).unwrap();

        // Symlinked `.git` (valid target and dangling) inside a real subdirectory must be rejected.
        let nested_sym = root.join("sub/sym-git");
        fs::create_dir_all(&nested_sym).unwrap();
        symlink(&outside_repo, nested_sym.join(".git")).unwrap();
        let err = check_no_nested_git_repos(&root).unwrap_err();
        assert!(
            err.contains("nested Git repository at") && err.contains("sym-git"),
            "expected nested Git repository error for symlinked .git, got: {err}"
        );
        fs::remove_dir_all(&nested_sym).unwrap();

        let nested_dangling = root.join("sub/dangling-git");
        fs::create_dir_all(&nested_dangling).unwrap();
        symlink(
            tmp.path().join("missing-git-target"),
            nested_dangling.join(".git"),
        )
        .unwrap();
        let err = check_no_nested_git_repos(&root).unwrap_err();
        assert!(
            err.contains("nested Git repository at") && err.contains("dangling-git"),
            "expected nested Git repository error for dangling .git symlink, got: {err}"
        );
        fs::remove_dir_all(&nested_dangling).unwrap();

        if !crate::test_common::skip_if_root(
            "unreadable directory checks in check_no_nested_git_repos_handles_symlinks_fifos_and_unreadable_dirs",
        ) {
            let mut perms = crate::test_common::PermissionsGuard::new();
            // Symlinked directory pointing to an unreadable external directory must not be followed.
            let outside_locked = tmp.path().join("outside-locked");
            fs::create_dir(&outside_locked).unwrap();
            perms.set_mode(&outside_locked, 0o000, 0o755);
            symlink(&outside_locked, root.join("sub/link-to-locked")).unwrap();
            let res = check_no_nested_git_repos(&root);
            fs::remove_file(root.join("sub/link-to-locked")).unwrap();
            perms.restore_now(&outside_locked);
            res.expect("symlink to unreadable external directory must not be followed");

            // Unreadable or non-traversable real subdirectories must fail closed.
            for (name, mode) in [
                ("mode_000", 0o000),
                ("mode_111", 0o111),
                ("mode_444", 0o444),
            ] {
                let locked = root.join("sub").join(name);
                fs::create_dir(&locked).unwrap();
                perms.set_mode(&locked, mode, 0o755);
                let res = check_no_nested_git_repos(&root);
                perms.restore_now(&locked);
                fs::remove_dir(&locked).unwrap();
                let err = res.unwrap_err();
                assert!(
                    err.contains("inspect worktree directories"),
                    "expected fail-closed error for mode {mode:o}, got: {err}"
                );
            }
        }
    }

    #[test]
    fn check_no_nested_git_repos_from_fd_stays_anchored_after_path_swap() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real_root = tmp.path().join("real-root");
        fs::create_dir_all(real_root.join("sub")).unwrap();
        fs::write(real_root.join(".git"), "gitdir: /somewhere\n").unwrap();

        let trap_root = tmp.path().join("trap-root");
        fs::create_dir_all(trap_root.join("sub/.git")).unwrap();

        // Open real_root FD, then swap the path to a symlink pointing to trap_root
        // (which contains a nested .git). Walking via the opened FD must stay
        // anchored to the original directory and ignore the swapped path.
        let root_fd = open_dir_checked(&real_root, true).unwrap();
        let moved_root = tmp.path().join("moved-root");
        fs::rename(&real_root, &moved_root).unwrap();
        symlink(&trap_root, &real_root).unwrap();

        check_no_nested_git_repos_from_fd(&root_fd, &real_root, true)
            .expect("walk must stay anchored to opened root_fd and ignore swapped path");

        // Conversely, opening trap_root and swapping its path to the clean directory
        // must still detect the nested .git inside the opened trap_root FD.
        let trap_fd = open_dir_checked(&trap_root, true).unwrap();
        let moved_trap = tmp.path().join("moved-trap");
        fs::rename(&trap_root, &moved_trap).unwrap();
        symlink(&moved_root, &trap_root).unwrap();

        let err = check_no_nested_git_repos_from_fd(&trap_fd, &trap_root, true).unwrap_err();
        assert!(
            err.contains("nested Git repository at"),
            "expected nested Git repository error via anchored FD, got: {err}"
        );
    }

    #[test]
    fn build_broad_pathspecs_collapses_parents_and_top_level_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        fs::create_dir(&root).unwrap();

        // 1. Subdirectory-only paths collapse to minimal deduplicated parent dirs,
        //    pruning descendants even when sibling names contain '-' (< '/').
        let mut owned: Vec<String> = (0..40)
            .map(|i| format!("archive/0000-0999/TASKS-{i}.md"))
            .collect();
        owned.push("archive/top.md".to_string());
        owned.push("archive-other/TASKS-99.md".to_string());
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let patterns = build_broad_pathspecs(&root, &refs, false).unwrap();
        assert_eq!(
            patterns,
            vec![
                BString::from(":(top,literal)archive"),
                BString::from(":(top,literal)archive-other"),
            ]
        );

        // 2. Two archive buckets collapse to exactly those two parent dirs.
        let bucket_owned: Vec<String> = (0..20)
            .map(|i| format!("archive/0000-0999/TASKS-{i}.md"))
            .chain((20..40).map(|i| format!("archive/1000-1999/TASKS-{i}.md")))
            .collect();
        let bucket_refs: Vec<&str> = bucket_owned.iter().map(String::as_str).collect();
        let bucket_patterns = build_broad_pathspecs(&root, &bucket_refs, false).unwrap();
        assert_eq!(
            bucket_patterns,
            vec![
                BString::from(":(top,literal)archive/0000-0999"),
                BString::from(":(top,literal)archive/1000-1999"),
            ]
        );

        // 3. >32 distinct buckets under `archive/` collapse to `:(top,literal)archive`.
        let many_buckets: Vec<String> = (0..40)
            .map(|i| format!("archive/b{i:02}/TASKS-{i}.md"))
            .collect();
        let many_refs: Vec<&str> = many_buckets.iter().map(String::as_str).collect();
        let many_patterns = build_broad_pathspecs(&root, &many_refs, false).unwrap();
        assert_eq!(many_patterns, vec![BString::from(":(top,literal)archive")]);
    }

    #[test]
    fn build_broad_pathspecs_excludes_unreferenced_top_level_dirs_without_following_symlinks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut perms = crate::test_common::PermissionsGuard::new();
        let root = tmp.path().join("wt");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("archive/0000-0999")).unwrap();
        fs::create_dir_all(root.join("storage")).unwrap();
        fs::create_dir_all(root.join("extra")).unwrap();
        fs::write(root.join("root-file.txt"), "hello\n").unwrap();

        let outside_locked = tmp.path().join("outside-locked");
        fs::create_dir(&outside_locked).unwrap();
        if !crate::test_common::skip_if_root(
            "unreadable symlink target in build_broad_pathspecs_excludes_unreferenced_top_level_dirs_without_following_symlinks",
        ) {
            perms.set_mode(&outside_locked, 0o000, 0o755);
        }
        symlink(&outside_locked, root.join("link-dir")).unwrap();

        let mut owned: Vec<String> = (0..35).map(|i| format!("TASKS-{i}.md")).collect();
        owned.push("archive/0000-0999/TASKS-100.md".to_string());
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();

        let patterns = build_broad_pathspecs(&root, &refs, false).unwrap();
        assert_eq!(
            patterns,
            vec![
                BString::from(":(top,exclude,literal)extra"),
                BString::from(":(top,exclude,literal)storage"),
            ]
        );

        // On case-insensitive repos, a top-level dir matching a referenced prefix
        // case-insensitively must not be excluded.
        let icase_refs: Vec<&str> = (0..35)
            .map(|_| "TASKS-0.md")
            .chain(std::iter::once("STORAGE/item.bin"))
            .collect();
        let icase_patterns = build_broad_pathspecs(&root, &icase_refs, true).unwrap();
        assert_eq!(
            icase_patterns,
            vec![
                BString::from(":(top,exclude,literal)archive"),
                BString::from(":(top,exclude,literal)extra"),
            ]
        );
    }

    #[test]
    fn open_unlocked_worktree_admin_dir_rejects_symlinks_non_dirs_locks_and_bad_names() {
        let tmp = tempfile::TempDir::new().unwrap();
        let common_dir = tmp.path().join("common");
        let worktrees_dir = common_dir.join("worktrees");
        let admin_dir = worktrees_dir.join("wt-1");
        fs::create_dir_all(&admin_dir).unwrap();

        // 1. Valid real directory without `locked` succeeds.
        assert!(open_unlocked_worktree_admin_dir(&common_dir, "wt-1").is_ok());

        // 2. Invalid admin directory names fail closed.
        for bad in ["", ".", "..", "a/b", "wt\0bad"] {
            let err = open_unlocked_worktree_admin_dir(&common_dir, bad)
                .err()
                .expect("invalid name must fail");
            assert!(
                err.contains("worktree admin directory name"),
                "expected invalid name error for {bad:?}, got: {err}"
            );
        }

        // 3. `locked` entry (regular file or dangling symlink) fails closed.
        let lock_file = admin_dir.join("locked");
        fs::write(&lock_file, "busy\n").unwrap();
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktree became locked".to_string())
        );
        fs::remove_file(&lock_file).unwrap();
        symlink(tmp.path().join("missing-lock-target"), &lock_file).unwrap();
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktree became locked".to_string())
        );
        fs::remove_file(&lock_file).unwrap();

        // 4. Non-traversable or unreadable admin dir fails closed (does not treat EACCES on
        //    `locked` as unlocked).
        if !crate::test_common::skip_if_root(
            "permission checks in open_unlocked_worktree_admin_dir_rejects_symlinks_non_dirs_locks_and_bad_names",
        ) {
            let mut perms = crate::test_common::PermissionsGuard::new();
            for mode in [0o000, 0o444, 0o111] {
                perms.set_mode(&admin_dir, mode, 0o755);
                let err = open_unlocked_worktree_admin_dir(&common_dir, "wt-1")
                    .err()
                    .expect("unreadable/non-traversable admin dir must fail");
                perms.restore_now(&admin_dir);
                assert!(
                    err.contains("inspect worktree"),
                    "expected inspect error for mode {mode:o}, got: {err}"
                );
            }
        }

        // 5. Symlinked (live and dangling), regular-file, FIFO, and missing `<commondir>/worktrees/<name>`.
        let outside_admin = tmp.path().join("outside-admin");
        fs::create_dir(&outside_admin).unwrap();
        fs::remove_dir(&admin_dir).unwrap();
        assert!(open_unlocked_worktree_admin_dir(&common_dir, "wt-1").is_err());

        symlink(&outside_admin, &admin_dir).unwrap();
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktree admin directory is not a real directory".to_string())
        );
        fs::remove_file(&admin_dir).unwrap();

        symlink(tmp.path().join("dangling-admin"), &admin_dir).unwrap();
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktree admin directory is not a real directory".to_string())
        );
        fs::remove_file(&admin_dir).unwrap();

        fs::write(&admin_dir, "not a dir\n").unwrap();
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktree admin directory is not a real directory".to_string())
        );
        fs::remove_file(&admin_dir).unwrap();

        crate::test_common::make_fifo(&admin_dir);
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktree admin directory is not a real directory".to_string())
        );
        fs::remove_file(&admin_dir).unwrap();

        // 6. Symlinked (live and dangling), regular-file, FIFO, and missing `<commondir>/worktrees`.
        let outside_worktrees = tmp.path().join("outside-worktrees");
        fs::create_dir_all(outside_worktrees.join("wt-1")).unwrap();
        fs::remove_dir(&worktrees_dir).unwrap();
        assert!(open_unlocked_worktree_admin_dir(&common_dir, "wt-1").is_err());

        symlink(&outside_worktrees, &worktrees_dir).unwrap();
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktrees admin directory is not a real directory".to_string())
        );
        fs::remove_file(&worktrees_dir).unwrap();

        symlink(tmp.path().join("dangling-worktrees"), &worktrees_dir).unwrap();
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktrees admin directory is not a real directory".to_string())
        );
        fs::remove_file(&worktrees_dir).unwrap();

        fs::write(&worktrees_dir, "not a dir\n").unwrap();
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktrees admin directory is not a real directory".to_string())
        );
        fs::remove_file(&worktrees_dir).unwrap();

        crate::test_common::make_fifo(&worktrees_dir);
        assert_eq!(
            open_unlocked_worktree_admin_dir(&common_dir, "wt-1").err(),
            Some("worktrees admin directory is not a real directory".to_string())
        );
        fs::remove_file(&worktrees_dir).unwrap();
    }

    #[test]
    fn remove_dir_all_at_stays_anchored_to_opened_fds_and_preserves_symlink_targets() {
        let tmp = tempfile::TempDir::new().unwrap();
        let common_dir = tmp.path().join("common");
        let worktrees_dir = common_dir.join("worktrees");
        let admin_dir = worktrees_dir.join("wt-1");
        fs::create_dir_all(admin_dir.join("logs/refs/heads")).unwrap();
        fs::write(admin_dir.join("HEAD"), "ref: refs/heads/wt-1\n").unwrap();
        fs::write(admin_dir.join("logs/refs/heads/wt-1"), "log\n").unwrap();
        crate::test_common::make_fifo(&admin_dir.join("pipe.fifo"));

        let outside_dir = tmp.path().join("outside-dir");
        fs::create_dir(&outside_dir).unwrap();
        fs::write(outside_dir.join("keep.txt"), "precious\n").unwrap();
        symlink(&outside_dir, admin_dir.join("link-to-outside")).unwrap();
        symlink(
            tmp.path().join("missing-target"),
            admin_dir.join("dangling-link"),
        )
        .unwrap();

        let trap_worktrees = tmp.path().join("trap-worktrees");
        fs::create_dir_all(trap_worktrees.join("wt-1")).unwrap();
        fs::write(trap_worktrees.join("wt-1/sentinel.txt"), "do-not-delete\n").unwrap();

        // Open verified FDs, then swap `<commondir>/worktrees` to a symlink pointing
        // at `trap_worktrees`.
        let opened_admin = open_unlocked_worktree_admin_dir(&common_dir, "wt-1").unwrap();
        let moved_worktrees = tmp.path().join("moved-worktrees");
        fs::rename(&worktrees_dir, &moved_worktrees).unwrap();
        symlink(&trap_worktrees, &worktrees_dir).unwrap();

        remove_dir_all_at(
            &opened_admin.worktrees_fd,
            &opened_admin.c_name,
            opened_admin.dir_fd,
            opened_admin.stat,
            "worktree admin directory identity changed",
        )
        .expect("FD-anchored removal must remove original admin dir");

        assert!(!moved_worktrees.join("wt-1").exists());
        assert!(outside_dir.join("keep.txt").exists());
        assert!(trap_worktrees.join("wt-1/sentinel.txt").exists());

        // If the entry under `worktrees_fd` is replaced with a different empty
        // directory before removal completes, the identity check must refuse to
        // remove the replacement directory.
        let wt2_dir = moved_worktrees.join("wt-2");
        fs::create_dir(&wt2_dir).unwrap();
        let opened_wt2 = open_unlocked_worktree_admin_dir(
            &{
                let c2 = tmp.path().join("common2");
                fs::create_dir(&c2).unwrap();
                fs::rename(&moved_worktrees, c2.join("worktrees")).unwrap();
                c2
            },
            "wt-2",
        )
        .unwrap();
        let c2_worktrees = tmp.path().join("common2/worktrees");
        fs::rename(c2_worktrees.join("wt-2"), tmp.path().join("moved-wt-2")).unwrap();
        fs::create_dir(c2_worktrees.join("wt-2")).unwrap();
        let err = remove_dir_all_at(
            &opened_wt2.worktrees_fd,
            &opened_wt2.c_name,
            opened_wt2.dir_fd,
            opened_wt2.stat,
            "worktree admin directory identity changed",
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("identity changed"),
            "expected identity changed error, got: {err}"
        );
        assert!(c2_worktrees.join("wt-2").exists());
    }

    #[test]
    fn case_folded_path_trie_merges_ascii_case_variants_and_targets() {
        let mut trie = CaseFoldedPathTrie::default();
        trie.insert("Archive/0000-0999/TASKS-1.md");
        trie.insert("archive/0000-0999/tasks-2.md");
        trie.insert("ARCHIVE/0000-0999");

        assert!(!trie.is_target);
        assert_eq!(trie.children.len(), 1);
        let archive = trie.children.get(b"archive".as_slice()).unwrap();
        assert!(!archive.is_target);
        assert_eq!(archive.children.len(), 1);
        let bucket = archive.children.get(b"0000-0999".as_slice()).unwrap();
        assert!(bucket.is_target);
        assert_eq!(bucket.children.len(), 2);
        assert!(bucket.children[b"tasks-1.md".as_slice()].is_target);
        assert!(bucket.children[b"tasks-2.md".as_slice()].is_target);
    }

    struct WorktreeRemovalFixture {
        _tmp: tempfile::TempDir,
        canon_tmp: PathBuf,
        repo: PathBuf,
        env: DiscoveryEnv,
        opened: OpenedRepository,
        real_parent: PathBuf,
        sym_parent: PathBuf,
        wt_real: PathBuf,
        wt_head: HeadInfo,
        wt_git_dir: PathBuf,
        wt_common_dir: PathBuf,
    }

    fn setup_worktree_removal_fixture(wt_name: &str) -> WorktreeRemovalFixture {
        let tmp = tempfile::TempDir::new().unwrap();
        let canon_tmp = fs::canonicalize(tmp.path()).unwrap();
        let repo = canon_tmp.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        crate::test_git::run_git(&repo, &["add", "README.md"]);
        crate::test_git::run_git(&repo, &["commit", "-m", "initial"]);

        let real_parent = canon_tmp.join("real-parent");
        fs::create_dir(&real_parent).unwrap();
        let sym_parent = canon_tmp.join("sym-parent");
        symlink(&real_parent, &sym_parent).unwrap();

        let wt_real = real_parent.join(wt_name);
        crate::test_git::run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                wt_name,
                wt_real.to_str().unwrap(),
                "main",
            ],
        );

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let wt_opened = open_fail_closed(&wt_real, &env, &OpenHooks::default()).unwrap();
        let wt_head = read_head(&wt_opened).unwrap();
        WorktreeRemovalFixture {
            _tmp: tmp,
            canon_tmp,
            repo,
            env,
            opened,
            real_parent,
            sym_parent,
            wt_real,
            wt_head,
            wt_git_dir: wt_opened.git_dir,
            wt_common_dir: wt_opened.common_dir,
        }
    }

    fn retarget_symlink(link: &Path, new_target: &Path) -> Result<(), String> {
        fs::remove_file(link).map_err(|e| e.to_string())?;
        symlink(new_target, link).map_err(|e| e.to_string())?;
        Ok(())
    }

    #[test]
    fn remove_worktree_refuses_retargeted_ancestor_before_audit_and_audits_original_checkout() {
        let fix = setup_worktree_removal_fixture("wt-rebind");
        let decoy_parent = fix.canon_tmp.join("decoy-parent");
        let decoy_wt = decoy_parent.join("wt-rebind");
        fs::create_dir_all(&decoy_wt).unwrap();
        fs::copy(fix.wt_real.join(".git"), decoy_wt.join(".git")).unwrap();
        fs::copy(fix.wt_real.join("README.md"), decoy_wt.join("README.md")).unwrap();

        let expected = ExpectedWorktreePaths {
            git_dir: fix.wt_git_dir.clone(),
            common_dir: fix.wt_common_dir.clone(),
            work_dir: fix.sym_parent.join("wt-rebind"),
        };

        // 1. Original checkout is dirty while the decoy is clean. Retargeting
        //    `sym_parent` to `decoy_parent` before audit must still audit
        //    `wt_real` (refusing as dirty) and preserve both directories + admin dir.
        let dirty_file = fix.wt_real.join("local-wip.txt");
        fs::write(&dirty_file, "unsaved work\n").unwrap();
        let retarget = || retarget_symlink(&fix.sym_parent, &decoy_parent);
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-rebind",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_audit: Some(&retarget),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            err.contains("worktree is dirty"),
            "expected audit of original dirty checkout, got: {err}"
        );
        assert!(dirty_file.exists());
        assert!(decoy_wt.join("README.md").exists());
        assert!(fix.opened.common_dir.join("worktrees/wt-rebind").exists());

        // 2. Even when the original checkout is clean, retargeting `sym_parent`
        //    before audit must fail the post-audit binding recheck and preserve
        //    both directories and the admin directory.
        fs::remove_file(&dirty_file).unwrap();
        retarget_symlink(&fix.sym_parent, &fix.real_parent).unwrap();
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-rebind",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_audit: Some(&retarget),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, "worktree directory identity changed");
        assert!(fix.wt_real.join("README.md").exists());
        assert!(decoy_wt.join("README.md").exists());
        assert!(fix.opened.common_dir.join("worktrees/wt-rebind").exists());
    }

    #[test]
    fn remove_worktree_refuses_retargeted_ancestor_after_audit_and_preserves_directories() {
        let fix = setup_worktree_removal_fixture("wt-after-audit");
        let other_parent = fix.canon_tmp.join("other-parent");
        let other_wt = other_parent.join("wt-after-audit");
        fs::create_dir_all(&other_wt).unwrap();
        fs::write(other_wt.join("sentinel.txt"), "keep-other\n").unwrap();

        let expected = ExpectedWorktreePaths {
            git_dir: fix.wt_git_dir.clone(),
            common_dir: fix.wt_common_dir.clone(),
            work_dir: fix.sym_parent.join("wt-after-audit"),
        };

        let retarget = || retarget_symlink(&fix.sym_parent, &other_parent);
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-after-audit",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_remove: Some(&retarget),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, "worktree directory identity changed");
        assert!(fix.wt_real.join("README.md").exists());
        assert!(other_wt.join("sentinel.txt").exists());
        assert!(
            fix.opened
                .common_dir
                .join("worktrees/wt-after-audit")
                .exists()
        );
    }

    #[test]
    fn remove_worktree_refuses_symlinked_canonical_parent_after_audit_even_for_same_inode() {
        let fix = setup_worktree_removal_fixture("wt-sym-parent");
        let moved_parent = fix.canon_tmp.join("moved-real-parent");
        let expected = ExpectedWorktreePaths {
            git_dir: fix.wt_git_dir.clone(),
            common_dir: fix.wt_common_dir.clone(),
            work_dir: fix.wt_real.clone(),
        };

        let swap_parent = || {
            fs::rename(&fix.real_parent, &moved_parent).map_err(|e| e.to_string())?;
            symlink(&moved_parent, &fix.real_parent).map_err(|e| e.to_string())?;
            Ok(())
        };
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-sym-parent",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_remove: Some(&swap_parent),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, "worktree directory identity changed");
        assert!(
            fs::symlink_metadata(&fix.real_parent)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(moved_parent.join("wt-sym-parent/README.md").exists());
        assert!(
            fix.opened
                .common_dir
                .join("worktrees/wt-sym-parent")
                .exists()
        );
    }

    #[test]
    fn remove_worktree_refuses_swapped_worktree_inode_and_leaf_symlink_after_audit() {
        let fix = setup_worktree_removal_fixture("wt-leaf-swap");
        let expected = ExpectedWorktreePaths {
            git_dir: fix.wt_git_dir.clone(),
            common_dir: fix.wt_common_dir.clone(),
            work_dir: fix.wt_real.clone(),
        };

        // 1. Replace `wt_real` with a new directory (different inode) after audit.
        let moved_wt = fix.canon_tmp.join("moved-wt");
        let swap_new_dir = || {
            fs::rename(&fix.wt_real, &moved_wt).map_err(|e| e.to_string())?;
            fs::create_dir(&fix.wt_real).map_err(|e| e.to_string())?;
            fs::write(fix.wt_real.join("sentinel.txt"), "keep-replacement\n")
                .map_err(|e| e.to_string())?;
            Ok(())
        };
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-leaf-swap",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_remove: Some(&swap_new_dir),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, "worktree directory identity changed");
        assert!(moved_wt.join("README.md").exists());
        assert!(fix.wt_real.join("sentinel.txt").exists());
        assert!(
            fix.opened
                .common_dir
                .join("worktrees/wt-leaf-swap")
                .exists()
        );

        // 2. Restore original worktree, then replace `wt_real` with a leaf symlink
        //    pointing to the moved worktree after audit.
        fs::remove_dir_all(&fix.wt_real).unwrap();
        fs::rename(&moved_wt, &fix.wt_real).unwrap();
        let moved_wt_2 = fix.canon_tmp.join("moved-wt-2");
        let swap_leaf_link = || {
            fs::rename(&fix.wt_real, &moved_wt_2).map_err(|e| e.to_string())?;
            symlink(&moved_wt_2, &fix.wt_real).map_err(|e| e.to_string())?;
            Ok(())
        };
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-leaf-swap",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_remove: Some(&swap_leaf_link),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, "worktree directory identity changed");
        assert!(
            fs::symlink_metadata(&fix.wt_real)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(moved_wt_2.join("README.md").exists());
        assert!(
            fix.opened
                .common_dir
                .join("worktrees/wt-leaf-swap")
                .exists()
        );
    }

    #[test]
    fn remove_worktree_refuses_post_audit_admin_lock_and_gitdir_rebind() {
        let fix = setup_worktree_removal_fixture("wt-admin-rebind");
        let expected = ExpectedWorktreePaths {
            git_dir: fix.wt_git_dir.clone(),
            common_dir: fix.wt_common_dir.clone(),
            work_dir: fix.wt_real.clone(),
        };
        let admin_dir = fix.opened.common_dir.join("worktrees/wt-admin-rebind");

        // 1. Worktree locked after audit must fail closed before deleting checkout.
        let lock_path = admin_dir.join("locked");
        let add_lock = || fs::write(&lock_path, "busy\n").map_err(|e| e.to_string());
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-admin-rebind",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_remove: Some(&add_lock),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, "worktree became locked");
        assert!(fix.wt_real.join("README.md").exists());
        assert!(admin_dir.exists());
        fs::remove_file(&lock_path).unwrap();

        // 2. Admin `gitdir` rebound to another directory after audit must fail closed.
        let other_dir = fix.canon_tmp.join("other-checkout");
        fs::create_dir(&other_dir).unwrap();
        let gitdir_file = admin_dir.join("gitdir");
        let orig_gitdir = fs::read(&gitdir_file).unwrap();
        let rebind_gitdir = || {
            fs::write(
                &gitdir_file,
                format!("{}\n", other_dir.join(".git").display()),
            )
            .map_err(|e| e.to_string())
        };
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-admin-rebind",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_remove: Some(&rebind_gitdir),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, "worktree registration path changed");
        assert!(fix.wt_real.join("README.md").exists());
        assert!(admin_dir.exists());
        fs::write(&gitdir_file, orig_gitdir).unwrap();
    }

    #[test]
    fn remove_worktree_refuses_when_status_audit_binding_cannot_be_established() {
        let fix = setup_worktree_removal_fixture("wt-unbindable");
        let expected = ExpectedWorktreePaths {
            git_dir: fix.wt_git_dir.clone(),
            common_dir: fix.wt_common_dir.clone(),
            work_dir: fix.wt_real.clone(),
        };
        let admin_dir = fix.opened.common_dir.join("worktrees/wt-unbindable");

        // 1. Platform/filesystem cannot resolve a pinned status-read path: must
        //    refuse and retain both the checkout and its registration.
        let fail_resolve = |_: &OpenedDirAt| Err("simulated unsupported volume".to_string());
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-unbindable",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                resolve_pinned_dir: Some(&fail_resolve),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            err.contains("cannot bind worktree status audit to pinned checkout"),
            "expected status-audit binding refusal, got: {err}"
        );
        assert!(fix.wt_real.join("README.md").exists());
        assert!(admin_dir.exists());

        // 2. Status-read candidate points at a different directory (mismatched inode):
        //    must fail verification and retain checkout, decoy, and registration.
        let decoy_dir = fix.canon_tmp.join("decoy-bind");
        fs::create_dir(&decoy_dir).unwrap();
        fs::write(decoy_dir.join("sentinel.txt"), "keep-decoy\n").unwrap();
        let mismatch_resolve = |_: &OpenedDirAt| Ok(decoy_dir.clone());
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-unbindable",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                resolve_pinned_dir: Some(&mismatch_resolve),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            err.contains("cannot bind worktree status audit to pinned checkout")
                && err.contains("identity mismatch"),
            "expected status-audit identity mismatch refusal, got: {err}"
        );
        assert!(fix.wt_real.join("README.md").exists());
        assert!(decoy_dir.join("sentinel.txt").exists());
        assert!(admin_dir.exists());

        // 3. Status-read candidate does not exist: must fail closed and retain both.
        let missing_path = fix.canon_tmp.join("missing-bind");
        let missing_resolve = |_: &OpenedDirAt| Ok(missing_path.clone());
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-unbindable",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                resolve_pinned_dir: Some(&missing_resolve),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            err.contains("cannot bind worktree status audit to pinned checkout"),
            "expected missing binding refusal, got: {err}"
        );
        assert!(fix.wt_real.join("README.md").exists());
        assert!(admin_dir.exists());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn remove_worktree_status_audit_reads_pinned_checkout_across_status_boundary_aba_swap() {
        let fix = setup_worktree_removal_fixture("wt-status-aba");
        let expected = ExpectedWorktreePaths {
            git_dir: fix.wt_git_dir.clone(),
            common_dir: fix.wt_common_dir.clone(),
            work_dir: fix.wt_real.clone(),
        };
        let admin_dir = fix.opened.common_dir.join("worktrees/wt-status-aba");

        // Prepare a clean decoy checkout with identical `.git`, tracked `README.md`,
        // and a `.gitignore` trying to hide `unsaved-wip.txt` if the audit read by path.
        let decoy_wt = fix.canon_tmp.join("decoy-clean-wt");
        fs::create_dir(&decoy_wt).unwrap();
        fs::copy(fix.wt_real.join(".git"), decoy_wt.join(".git")).unwrap();
        fs::copy(fix.wt_real.join("README.md"), decoy_wt.join("README.md")).unwrap();
        fs::write(decoy_wt.join(".gitignore"), "unsaved-wip.txt\n").unwrap();

        // Make the real pinned checkout dirty (both untracked and tracked modification).
        let dirty_file = fix.wt_real.join("unsaved-wip.txt");
        fs::write(&dirty_file, "do not lose\n").unwrap();
        fs::write(fix.wt_real.join("README.md"), "modified in real checkout\n").unwrap();

        // At the status-read boundary, swap the live pathname to the clean decoy,
        // and (if status had mistakenly passed) swap the real checkout back before
        // post-audit endpoint verification so endpoint identities would match.
        let moved_real = fix.canon_tmp.join("moved-real-wt");
        let swap_to_decoy = || {
            fs::rename(&fix.wt_real, &moved_real).map_err(|e| e.to_string())?;
            fs::rename(&decoy_wt, &fix.wt_real).map_err(|e| e.to_string())?;
            Ok(())
        };
        let swap_back = || {
            fs::rename(&fix.wt_real, &decoy_wt).map_err(|e| e.to_string())?;
            fs::rename(&moved_real, &fix.wt_real).map_err(|e| e.to_string())?;
            Ok(())
        };

        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-status-aba",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_status: Some(&swap_to_decoy),
                before_remove: Some(&swap_back),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            err.contains("worktree is dirty")
                && err.contains("README.md")
                && err.contains("unsaved-wip.txt"),
            "expected pinned status audit to detect dirty real checkout despite ABA swap, got: {err}"
        );
        // Real dirty checkout (now at `moved_real`), decoy (at `wt_real`), and admin dir are all preserved.
        assert_eq!(
            fs::read_to_string(moved_real.join("unsaved-wip.txt")).unwrap(),
            "do not lose\n"
        );
        assert_eq!(
            fs::read_to_string(moved_real.join("README.md")).unwrap(),
            "modified in real checkout\n"
        );
        assert!(fix.wt_real.join("README.md").exists());
        assert!(admin_dir.exists());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn remove_worktree_audit_reads_pinned_admin_index_across_aba_swap() {
        let fix = setup_worktree_removal_fixture("wt-admin-index-aba");
        let expected = ExpectedWorktreePaths {
            git_dir: fix.wt_git_dir.clone(),
            common_dir: fix.wt_common_dir.clone(),
            work_dir: fix.wt_real.clone(),
        };
        let admin_dir = fix.opened.common_dir.join("worktrees/wt-admin-index-aba");

        // Snapshot a clean decoy copy of the admin directory BEFORE staging changes.
        let decoy_admin = fix.canon_tmp.join("decoy-admin-clean");
        fs::create_dir(&decoy_admin).unwrap();
        for entry in fs::read_dir(&admin_dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                fs::copy(entry.path(), decoy_admin.join(entry.file_name())).unwrap();
            }
        }

        // Stage a new file in the real worktree's index, then remove it from the
        // worktree? Better: keep it staged and present so only the real admin index
        // records it as staged (`STATUS_INDEX_NEW`), while decoy admin has clean index
        // and clean worktree file won't match. Actually keep worktree clean (revert
        // worktree file to match staged? If staged differs from HEAD, tree-index diff
        // reports staged change regardless of worktree!).
        fs::write(fix.wt_real.join("README.md"), "staged content\n").unwrap();
        crate::test_git::run_git(&fix.wt_real, &["add", "README.md"]);
        // Restore worktree file to HEAD so only the real admin `index` is dirty!
        fs::write(fix.wt_real.join("README.md"), "hello\n").unwrap();

        let moved_admin = fix.canon_tmp.join("moved-admin-real");
        let swap_admin_to_decoy = || {
            fs::rename(&admin_dir, &moved_admin).map_err(|e| e.to_string())?;
            fs::rename(&decoy_admin, &admin_dir).map_err(|e| e.to_string())?;
            Ok(())
        };
        let swap_admin_back = || {
            fs::rename(&admin_dir, &decoy_admin).map_err(|e| e.to_string())?;
            fs::rename(&moved_admin, &admin_dir).map_err(|e| e.to_string())?;
            Ok(())
        };

        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-admin-index-aba",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_audit: Some(&swap_admin_to_decoy),
                before_remove: Some(&swap_admin_back),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            err.contains("worktree is dirty") && err.contains("staged"),
            "expected pinned admin index audit to detect staged change despite admin ABA swap, got: {err}"
        );
        assert!(fix.wt_real.join("README.md").exists());
        assert!(moved_admin.join("index").exists());
        assert!(admin_dir.join("index").exists());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn remove_worktree_audit_reads_pinned_admin_head_and_operation_lock_across_aba_swap() {
        let fix = setup_worktree_removal_fixture("wt-admin-head-aba");
        let expected = ExpectedWorktreePaths {
            git_dir: fix.wt_git_dir.clone(),
            common_dir: fix.wt_common_dir.clone(),
            work_dir: fix.wt_real.clone(),
        };
        let admin_dir = fix.opened.common_dir.join("worktrees/wt-admin-head-aba");

        let copy_admin_files = |src: &Path, dst: &Path| {
            if dst.exists() {
                fs::remove_dir_all(dst).unwrap();
            }
            fs::create_dir(dst).unwrap();
            for entry in fs::read_dir(src).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
                }
            }
        };

        // 1. Operation lock (`MERGE_HEAD`) present in pinned real admin dir while
        //    live admin pathname is swapped to a clean decoy without `MERGE_HEAD`.
        let decoy_admin = fix.canon_tmp.join("decoy-admin-idle");
        copy_admin_files(&admin_dir, &decoy_admin);
        fs::write(admin_dir.join("MERGE_HEAD"), "0123456789abcdef\n").unwrap();

        let moved_admin = fix.canon_tmp.join("moved-admin-op");
        let swap_to_decoy = || {
            fs::rename(&admin_dir, &moved_admin).map_err(|e| e.to_string())?;
            fs::rename(&decoy_admin, &admin_dir).map_err(|e| e.to_string())?;
            Ok(())
        };
        let swap_back = || {
            fs::rename(&admin_dir, &decoy_admin).map_err(|e| e.to_string())?;
            fs::rename(&moved_admin, &admin_dir).map_err(|e| e.to_string())?;
            Ok(())
        };
        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-admin-head-aba",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_audit: Some(&swap_to_decoy),
                before_remove: Some(&swap_back),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert!(
            err.contains("Git operation in progress") && err.contains("MERGE_HEAD"),
            "expected pinned admin op-lock check to detect MERGE_HEAD despite ABA swap, got: {err}"
        );
        // Restore real admin dir and clean up MERGE_HEAD.
        fs::rename(&admin_dir, &decoy_admin).unwrap();
        fs::rename(&moved_admin, &admin_dir).unwrap();
        fs::remove_file(admin_dir.join("MERGE_HEAD")).unwrap();

        // 2. HEAD changed in pinned real admin dir while live admin pathname is
        //    swapped to a decoy whose HEAD still matches `expected_head`.
        copy_admin_files(&admin_dir, &decoy_admin);
        let head_oid = fix.wt_head.id.unwrap();
        fs::write(admin_dir.join("HEAD"), format!("{head_oid}\n")).unwrap();

        let err = remove_worktree_with_cwd_and_config_with_hooks(
            &fix.opened,
            &fix.env,
            "wt-admin-head-aba",
            &expected,
            &fix.wt_head,
            true,
            Some(&fix.repo),
            None,
            None,
            &RemoveWorktreeHooks {
                before_audit: Some(&swap_to_decoy),
                before_remove: Some(&swap_back),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert_eq!(err, "worktree HEAD changed");
        assert!(fix.wt_real.join("README.md").exists());
        assert!(moved_admin.join("HEAD").exists());
    }

    #[test]
    fn remove_created_worktree_admin_enforces_ownership_identity_and_preserves_replacements() {
        let tmp = tempfile::TempDir::new().unwrap();
        let common_dir = tmp.path().join(".git");
        let worktrees_dir = common_dir.join("worktrees");
        let admin_dir = worktrees_dir.join("wt-owned");
        fs::create_dir_all(&admin_dir).unwrap();

        let gitdir_line = b"/tmp/checkout/.git\n".to_vec();
        fs::write(admin_dir.join("gitdir"), &gitdir_line).unwrap();
        fs::write(admin_dir.join("HEAD"), b"0123456789abcdef\n").unwrap();

        let make_evidence = |dir: &Path| CreatedWorktreeAdmin {
            common_dir: common_dir.clone(),
            name: "wt-owned".to_string(),
            common_id: FileIdentity::from_metadata(&fs::symlink_metadata(&common_dir).unwrap()),
            worktrees_id: FileIdentity::from_metadata(
                &fs::symlink_metadata(&worktrees_dir).unwrap(),
            ),
            admin_id: FileIdentity::from_metadata(&fs::symlink_metadata(dir).unwrap()),
            expected_gitdir_line: Some(gitdir_line.clone()),
            gitdir_file_id: Some(FileIdentity::from_metadata(
                &fs::symlink_metadata(dir.join("gitdir")).unwrap(),
            )),
            head_file_id: Some(FileIdentity::from_metadata(
                &fs::symlink_metadata(dir.join("HEAD")).unwrap(),
            )),
        };

        let evidence = make_evidence(&admin_dir);

        // 1. Locked admin dir is refused and preserved.
        fs::write(admin_dir.join("locked"), b"busy\n").unwrap();
        assert_eq!(
            remove_created_worktree_admin(&evidence).unwrap_err(),
            "worktree became locked"
        );
        assert!(admin_dir.exists());
        fs::remove_file(admin_dir.join("locked")).unwrap();

        // 2. Modified gitdir contents (even same inode) are refused and preserved.
        fs::write(admin_dir.join("gitdir"), b"/tmp/other/.git\n").unwrap();
        assert_eq!(
            remove_created_worktree_admin(&evidence).unwrap_err(),
            "worktree registration path changed"
        );
        assert!(admin_dir.exists());
        fs::write(admin_dir.join("gitdir"), &gitdir_line).unwrap();

        // 3. Replaced admin dir (different inode) is refused and preserved.
        let moved = tmp.path().join("moved-admin");
        fs::rename(&admin_dir, &moved).unwrap();
        fs::create_dir(&admin_dir).unwrap();
        fs::write(admin_dir.join("sentinel.txt"), b"keep-replacement\n").unwrap();
        assert_eq!(
            remove_created_worktree_admin(&evidence).unwrap_err(),
            "worktree admin directory identity changed"
        );
        assert_eq!(
            fs::read(admin_dir.join("sentinel.txt")).unwrap(),
            b"keep-replacement\n"
        );

        // 4. Symlinked admin dir is refused without touching outside target.
        fs::remove_dir_all(&admin_dir).unwrap();
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"outside\n").unwrap();
        symlink(&outside, &admin_dir).unwrap();
        assert_eq!(
            remove_created_worktree_admin(&evidence).unwrap_err(),
            "worktree admin directory is not a real directory"
        );
        assert!(
            fs::symlink_metadata(&admin_dir)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"outside\n");
        fs::remove_file(&admin_dir).unwrap();

        // 5. Restored original matching evidence removes cleanly.
        fs::rename(&moved, &admin_dir).unwrap();
        remove_created_worktree_admin(&evidence).unwrap();
        assert!(!admin_dir.exists());
    }

    fn capture_fixture_worktree_identity(fix: &WorktreeRemovalFixture) -> VerifiedWorktreeIdentity {
        let common_canon = fs::canonicalize(&fix.wt_common_dir).unwrap();
        let common_meta = fs::symlink_metadata(&common_canon).unwrap();
        let admin_id = crate::safe_fs::capture_verified_dir_identity(&fix.wt_git_dir).unwrap();
        let checkout_id = crate::safe_fs::capture_verified_dir_identity(&fix.wt_real).unwrap();
        VerifiedWorktreeIdentity {
            common_dir: common_canon,
            common_id: FileIdentity::from_metadata(&common_meta),
            admin: admin_id,
            checkout: checkout_id,
        }
    }

    fn clone_dir_entries_shallow(src: &Path, dst: &Path) {
        fs::create_dir(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let from = entry.path();
            let to = dst.join(entry.file_name());
            let meta = fs::symlink_metadata(&from).unwrap();
            if meta.file_type().is_dir() {
                clone_dir_entries_shallow(&from, &to);
            } else {
                fs::copy(&from, &to).unwrap();
            }
        }
    }

    #[test]
    fn remove_worktree_enforces_expected_identity_and_preserves_swapped_checkout_or_admin() {
        // 1. Pre-audit swapped checkout (same path, clean valid Git worktree, different inode)
        //    must be rejected before removal and both directories preserved.
        let fix1 = setup_worktree_removal_fixture("wt-id-checkout");
        let id1 = capture_fixture_worktree_identity(&fix1);
        let expected1 = ExpectedWorktreePaths {
            git_dir: fix1.wt_git_dir.clone(),
            common_dir: fix1.wt_common_dir.clone(),
            work_dir: fix1.wt_real.clone(),
        };
        let moved_checkout1 = fix1.canon_tmp.join("moved-checkout-1");
        fs::rename(&fix1.wt_real, &moved_checkout1).unwrap();
        clone_dir_entries_shallow(&moved_checkout1, &fix1.wt_real);
        let err1 = remove_worktree_with_cwd_and_config_with_hooks(
            &fix1.opened,
            &fix1.env,
            "wt-id-checkout",
            &expected1,
            &fix1.wt_head,
            false,
            Some(&fix1.repo),
            None,
            Some(&id1),
            &RemoveWorktreeHooks::default(),
        )
        .unwrap_err();
        assert_eq!(err1, "worktree directory identity changed");
        assert!(fix1.wt_real.join("README.md").is_file());
        assert!(fix1.wt_git_dir.is_dir());

        // Restoring original checkout removes cleanly when identities match.
        fs::remove_dir_all(&fix1.wt_real).unwrap();
        fs::rename(&moved_checkout1, &fix1.wt_real).unwrap();
        remove_worktree_with_cwd_and_config_with_hooks(
            &fix1.opened,
            &fix1.env,
            "wt-id-checkout",
            &expected1,
            &fix1.wt_head,
            false,
            Some(&fix1.repo),
            None,
            Some(&id1),
            &RemoveWorktreeHooks::default(),
        )
        .unwrap();
        assert!(!fix1.wt_real.exists());
        assert!(!fix1.wt_git_dir.exists());

        // 2. Pre-audit swapped admin registration (same path, valid files, different inode)
        //    must be rejected and both checkout and replacement admin preserved.
        let fix2 = setup_worktree_removal_fixture("wt-id-admin");
        let id2 = capture_fixture_worktree_identity(&fix2);
        let expected2 = ExpectedWorktreePaths {
            git_dir: fix2.wt_git_dir.clone(),
            common_dir: fix2.wt_common_dir.clone(),
            work_dir: fix2.wt_real.clone(),
        };
        let moved_admin2 = fix2.canon_tmp.join("moved-admin-2");
        fs::rename(&fix2.wt_git_dir, &moved_admin2).unwrap();
        clone_dir_entries_shallow(&moved_admin2, &fix2.wt_git_dir);
        let err2 = remove_worktree_with_cwd_and_config_with_hooks(
            &fix2.opened,
            &fix2.env,
            "wt-id-admin",
            &expected2,
            &fix2.wt_head,
            false,
            Some(&fix2.repo),
            None,
            Some(&id2),
            &RemoveWorktreeHooks::default(),
        )
        .unwrap_err();
        assert_eq!(err2, "worktree admin directory identity changed");
        assert!(fix2.wt_real.join("README.md").is_file());
        assert!(fix2.wt_git_dir.join("HEAD").is_file());

        // 3. Post-audit (`before_remove`) swapped admin registration must also be rejected
        //    and preserved.
        fs::remove_dir_all(&fix2.wt_git_dir).unwrap();
        fs::rename(&moved_admin2, &fix2.wt_git_dir).unwrap();
        let moved_admin3 = fix2.canon_tmp.join("moved-admin-3");
        let swap_admin_post_audit = || {
            fs::rename(&fix2.wt_git_dir, &moved_admin3).map_err(|e| e.to_string())?;
            clone_dir_entries_shallow(&moved_admin3, &fix2.wt_git_dir);
            Ok(())
        };
        let err3 = remove_worktree_with_cwd_and_config_with_hooks(
            &fix2.opened,
            &fix2.env,
            "wt-id-admin",
            &expected2,
            &fix2.wt_head,
            false,
            Some(&fix2.repo),
            None,
            Some(&id2),
            &RemoveWorktreeHooks {
                before_remove: Some(&swap_admin_post_audit),
                ..RemoveWorktreeHooks::default()
            },
        )
        .unwrap_err();
        assert_eq!(err3, "worktree admin directory identity changed");
        assert!(fix2.wt_real.join("README.md").is_file());
        assert!(fix2.wt_git_dir.join("HEAD").is_file());
    }

    #[test]
    fn open_verified_worktree_with_config_override_accepts_original_and_rejects_swapped_identities()
    {
        let fix = setup_worktree_removal_fixture("wt-open-id");
        let id = capture_fixture_worktree_identity(&fix);
        let override_records = fix.opened.effective_records.clone();

        // 1. Original matching checkout and admin identities are accepted.
        let opened = open_verified_worktree_with_config_override(
            &fix.wt_real,
            "wt-open-id",
            &id,
            &fix.env,
            &OpenHooks::default(),
            &override_records,
        )
        .unwrap();
        assert_eq!(opened.git_dir, id.admin.canonical_path);
        assert_eq!(
            opened.work_dir.as_deref(),
            Some(id.checkout.canonical_path.as_path())
        );
        drop(opened);

        // 2. Replaced checkout directory (new inode) is rejected.
        let moved_checkout = fix.canon_tmp.join("moved-open-checkout");
        fs::rename(&fix.wt_real, &moved_checkout).unwrap();
        clone_dir_entries_shallow(&moved_checkout, &fix.wt_real);
        let err_checkout = open_verified_worktree_with_config_override(
            &fix.wt_real,
            "wt-open-id",
            &id,
            &fix.env,
            &OpenHooks::default(),
            &override_records,
        )
        .map(|_| ())
        .expect_err("swapped checkout must be rejected");
        assert_eq!(err_checkout, "worktree directory identity changed");
        fs::remove_dir_all(&fix.wt_real).unwrap();
        fs::rename(&moved_checkout, &fix.wt_real).unwrap();

        // 3. Replaced admin directory (new inode) is rejected.
        let moved_admin = fix.canon_tmp.join("moved-open-admin");
        fs::rename(&fix.wt_git_dir, &moved_admin).unwrap();
        clone_dir_entries_shallow(&moved_admin, &fix.wt_git_dir);
        let err_admin = open_verified_worktree_with_config_override(
            &fix.wt_real,
            "wt-open-id",
            &id,
            &fix.env,
            &OpenHooks::default(),
            &override_records,
        )
        .map(|_| ())
        .expect_err("swapped admin must be rejected");
        assert_eq!(err_admin, "worktree admin directory identity changed");
        fs::remove_dir_all(&fix.wt_git_dir).unwrap();
        fs::rename(&moved_admin, &fix.wt_git_dir).unwrap();

        // 4. Redirected `<checkout>/.git` pointing to another admin dir is rejected even
        //    while both original directory inodes remain untouched.
        let decoy_admin = fix.opened.common_dir.join("worktrees/decoy-admin");
        clone_dir_entries_shallow(&fix.wt_git_dir, &decoy_admin);
        let orig_dot_git = fs::read(fix.wt_real.join(".git")).unwrap();
        fs::write(
            fix.wt_real.join(".git"),
            format!("gitdir: {}\n", decoy_admin.display()),
        )
        .unwrap();
        let err_redirect = open_verified_worktree_with_config_override(
            &fix.wt_real,
            "wt-open-id",
            &id,
            &fix.env,
            &OpenHooks::default(),
            &override_records,
        )
        .map(|_| ())
        .expect_err("redirected .git must be rejected");
        assert_eq!(err_redirect, "worktree admin directory identity changed");
        fs::write(fix.wt_real.join(".git"), orig_dot_git).unwrap();
    }
}
