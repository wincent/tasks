use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use gix::attrs;
use gix::bstr::{BStr, BString, ByteSlice};
use gix::filter::plumbing as gix_filter;
use gix::index::entry::{Flags, Mode, Stat};
use gix::merge::blob::builtin_driver::text::Labels;
use gix::merge::plumbing as gix_merge;
use gix::objs::tree::EntryKind;
use gix::prelude::Write as ObjWrite;
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{ConfigRecord, OpenedRepository, parse_git_bool};
use crate::info_rules::{PreparedAttributesStack, ValidatedInfoRules, build_attributes_stack};
use crate::safe_fs::{
    DirCleanliness, MAX_CONFIG_BYTES, SafeFsError, WorktreeEntryKind, check_no_symlinked_parents,
    ensure_worktree_empty_dir, inspect_worktree_entry, open_regular_truncate,
    read_bounded_regular_file, remove_worktree_empty_dir, remove_worktree_empty_dir_tree,
    remove_worktree_entry, validate_worktree_rel_path, write_worktree_file, write_worktree_symlink,
};
use crate::transactions::validate_index_format_file;
use crate::worktrees::{configured_external_filters, safe_filter_options_from_records};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SparseMergeError {
    Conflict,
    MultipleMergeBases,
    ExternalMergeDriver { path: String, driver: String },
    ExternalFilter { path: String, driver: String },
    StagedConflict(String),
    DirtyWorktree(String),
    Other(String),
}

impl std::fmt::Display for SparseMergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SparseMergeError::Conflict => f.write_str("merge conflicts"),
            SparseMergeError::MultipleMergeBases => {
                f.write_str("cannot merge commits with multiple merge bases (criss-cross history)")
            }
            SparseMergeError::ExternalMergeDriver { path, driver } => write!(
                f,
                "path '{path}' requires external merge driver '{driver}'; tasks does not execute external drivers (no text fallback)"
            ),
            SparseMergeError::ExternalFilter { path, driver } => write!(
                f,
                "path '{path}' requires external filter '{driver}'; tasks does not execute external filters"
            ),
            SparseMergeError::StagedConflict(p) => {
                write!(f, "merge would overwrite staged changes at \"{p}\"")
            }
            SparseMergeError::DirtyWorktree(msg) => f.write_str(msg),
            SparseMergeError::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SparseMergeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TreeEntry {
    id: gix::ObjectId,
    mode: Mode,
}

#[derive(Debug, Clone, Copy, Default)]
struct TreeDiffEntry {
    before: Option<TreeEntry>,
    after: Option<TreeEntry>,
}

#[derive(Debug, Clone)]
struct SparsePolicy {
    enabled: bool,
    cone: bool,
    ignore_case: bool,
    patterns: Vec<u8>,
    source_path: std::path::PathBuf,
}

fn read_sparse_policy(opened: &OpenedRepository) -> Result<SparsePolicy, SparseMergeError> {
    let enabled = last_bool(&opened.effective_records, "core.sparsecheckout", false)
        .map_err(SparseMergeError::Other)?;
    let ignore_case = last_bool(&opened.effective_records, "core.ignorecase", false)
        .map_err(SparseMergeError::Other)?;
    let cone = last_bool(&opened.effective_records, "core.sparsecheckoutcone", false)
        .map_err(SparseMergeError::Other)?;
    let source_path = opened.git_dir.join("info").join("sparse-checkout");
    if !enabled {
        return Ok(SparsePolicy {
            enabled: false,
            cone,
            ignore_case,
            patterns: Vec::new(),
            source_path,
        });
    }
    // Strictly per-worktree `git_dir/info/sparse-checkout`, O_NOFOLLOW | O_NONBLOCK.
    // Never falls back to `common_dir/info/sparse-checkout`.
    match read_bounded_regular_file(&source_path, true, MAX_CONFIG_BYTES) {
        Ok((patterns, _)) => Ok(SparsePolicy {
            enabled: true,
            cone,
            ignore_case,
            patterns,
            source_path,
        }),
        Err(SafeFsError::NotRegularFile) => Err(SparseMergeError::Other(
            "sparse-checkout patterns must be a regular file".to_string(),
        )),
        Err(e) => Err(SparseMergeError::Other(format!(
            "read sparse-checkout patterns: {e}"
        ))),
    }
}

fn last_bool(records: &[ConfigRecord], key: &str, fallback: bool) -> Result<bool, String> {
    let mut val = fallback;
    for rec in records {
        if rec.key == key {
            val = parse_git_bool(rec.value.as_deref())?;
        }
    }
    Ok(val)
}

fn last_string(records: &[ConfigRecord], key: &str) -> Option<String> {
    let mut out = None;
    for rec in records {
        if rec.key == key {
            out = rec.value.clone();
        }
    }
    out
}

/// Extract configured non-empty `merge.<name>.driver` entries.
fn configured_external_merge_drivers(records: &[ConfigRecord]) -> HashSet<String> {
    let mut set = HashSet::new();
    for rec in records {
        let Some(rest) = rec.key.strip_prefix("merge.") else {
            continue;
        };
        let Some(name) = rest.strip_suffix(".driver") else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let non_empty = rec.value.as_deref().is_some_and(|v| !v.trim().is_empty());
        if non_empty {
            set.insert(name.to_owned());
        } else {
            set.remove(name);
        }
    }
    set
}

fn index_has_conflicts(index: &gix::index::State) -> bool {
    index
        .entries()
        .iter()
        .any(|e| e.stage() != gix::index::entry::Stage::Unconflicted)
}

fn protect_options_from_records(
    records: &[ConfigRecord],
) -> Result<gix::validate::path::component::Options, SparseMergeError> {
    let protect_windows = cfg!(windows);
    let protect_hfs = last_bool(records, "core.protecthfs", cfg!(target_os = "macos"))
        .map_err(SparseMergeError::Other)?;
    let protect_ntfs =
        last_bool(records, "core.protectntfs", true).map_err(SparseMergeError::Other)?;
    Ok(gix::validate::path::component::Options {
        protect_windows,
        protect_hfs,
        protect_ntfs,
    })
}

fn validate_path_components(
    path: &BStr,
    mode: Option<Mode>,
    protect: gix::validate::path::component::Options,
) -> Result<(), SparseMergeError> {
    let parts = validate_worktree_rel_path(path.as_bytes()).map_err(SparseMergeError::Other)?;
    if let Some(entry_mode) = mode {
        for &seg in &parts {
            gix::validate::path::component(seg.as_bstr(), None, protect).map_err(|err| {
                SparseMergeError::Other(format!("The path \"{path}\" is invalid: {err}"))
            })?;
        }
        if let Some(&leaf) = parts.last() {
            let leaf_mode = (entry_mode == Mode::SYMLINK)
                .then_some(gix::validate::path::component::Mode::Symlink);
            gix::validate::path::component(leaf.as_bstr(), leaf_mode, protect).map_err(|err| {
                SparseMergeError::Other(format!("The path \"{path}\" is invalid: {err}"))
            })?;
        }
    }
    Ok(())
}

fn join_entry_path(prefix: &BStr, name: &BStr) -> BString {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        let mut out = BString::new(Vec::with_capacity(prefix.len() + 1 + name.len()));
        out.extend_from_slice(prefix);
        out.push(b'/');
        out.extend_from_slice(name);
        out
    }
}

fn read_tree_bytes(
    repo: &gix::Repository,
    id: gix::ObjectId,
    label: &'static str,
) -> Result<Vec<u8>, SparseMergeError> {
    let mut tree = repo
        .find_tree(id)
        .map_err(|e| SparseMergeError::Other(format!("read {label}: {e}")))?;
    Ok(std::mem::take(&mut tree.data))
}

#[derive(Debug, Clone, Copy)]
struct RawTreeEntry<'a> {
    raw_mode: &'a [u8],
    is_tree: bool,
    filename: &'a BStr,
    oid: &'a gix::hash::oid,
}

#[derive(Debug, Clone)]
struct RawTreeIter<'a> {
    data: &'a [u8],
    hash_len: usize,
}

impl<'a> RawTreeIter<'a> {
    fn from_bytes(data: &'a [u8], hash_kind: gix::hash::Kind) -> Self {
        Self {
            data,
            hash_len: hash_kind.len_in_bytes(),
        }
    }

    fn offset_to_next_entry(&self, buf: &[u8]) -> usize {
        let before = buf.as_ptr() as usize;
        let after = self.data.as_ptr() as usize;
        debug_assert!(before <= after && after <= before + buf.len());
        after - before
    }
}

fn parse_raw_tree_entry<'a>(
    data: &'a [u8],
    hash_len: usize,
) -> Option<(&'a [u8], RawTreeEntry<'a>)> {
    let space_pos = data.find_byte(b' ')?;
    let raw_mode = &data[..space_pos];
    if raw_mode.is_empty() {
        return None;
    }
    let mut mode_u32 = 0u32;
    for &b in raw_mode {
        if !(b'0'..=b'7').contains(&b) {
            return None;
        }
        mode_u32 = mode_u32.checked_mul(8)?.checked_add(u32::from(b - b'0'))?;
    }
    let after_space = &data[space_pos + 1..];
    let nul_pos = after_space.find_byte(0)?;
    let filename = after_space[..nul_pos].as_bstr();
    let after_nul = &after_space[nul_pos + 1..];
    if after_nul.len() < hash_len {
        return None;
    }
    let (oid_bytes, rest) = after_nul.split_at(hash_len);
    let oid = gix::hash::oid::try_from_bytes(oid_bytes).ok()?;
    let is_tree = (mode_u32 & 0o170000) == 0o040000;
    Some((
        rest,
        RawTreeEntry {
            raw_mode,
            is_tree,
            filename,
            oid,
        },
    ))
}

impl<'a> Iterator for RawTreeIter<'a> {
    type Item = Result<RawTreeEntry<'a>, &'static str>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.data.is_empty() {
            return None;
        }
        match parse_raw_tree_entry(self.data, self.hash_len) {
            Some((rest, entry)) => {
                self.data = rest;
                Some(Ok(entry))
            }
            None => {
                self.data = &[];
                Some(Err("malformed raw tree entry"))
            }
        }
    }
}

fn canonical_tree_entry_kind(raw_mode: &[u8]) -> Option<EntryKind> {
    match raw_mode {
        b"40000" => Some(EntryKind::Tree),
        b"100644" => Some(EntryKind::Blob),
        b"100755" => Some(EntryKind::BlobExecutable),
        b"120000" => Some(EntryKind::Link),
        b"160000" => Some(EntryKind::Commit),
        _ => None,
    }
}

fn index_mode_from_entry_kind(kind: EntryKind) -> Mode {
    match kind {
        EntryKind::Blob => Mode::FILE,
        EntryKind::BlobExecutable => Mode::FILE_EXECUTABLE,
        EntryKind::Link => Mode::SYMLINK,
        EntryKind::Commit => Mode::COMMIT,
        EntryKind::Tree => Mode::DIR,
    }
}

fn validate_raw_tree_entry(
    entry: RawTreeEntry<'_>,
    parent_path: &BStr,
    protect: gix::validate::path::component::Options,
) -> Result<EntryKind, SparseMergeError> {
    let Some(kind) = canonical_tree_entry_kind(entry.raw_mode) else {
        let mode_str = entry.raw_mode.as_bstr();
        let display_path = join_entry_path(parent_path, entry.filename);
        return Err(SparseMergeError::Other(format!(
            "invalid tree entry mode \"{mode_str}\" at \"{display_path}\""
        )));
    };
    if entry.filename.contains(&0) {
        let display_path = join_entry_path(parent_path, entry.filename);
        return Err(SparseMergeError::Other(format!(
            "The path \"{display_path}\" is invalid: path contains NUL byte"
        )));
    }
    let component_mode =
        (kind == EntryKind::Link).then_some(gix::validate::path::component::Mode::Symlink);
    gix::validate::path::component(entry.filename, component_mode, protect).map_err(|err| {
        let display_path = join_entry_path(parent_path, entry.filename);
        SparseMergeError::Other(format!("The path \"{display_path}\" is invalid: {err}"))
    })?;
    Ok(kind)
}

#[derive(Default)]
struct RawTreeOrderChecker<'a> {
    prev: Option<(&'a BStr, bool)>,
    seen_names: HashSet<&'a [u8]>,
}

impl<'a> RawTreeOrderChecker<'a> {
    fn check(
        &mut self,
        entry: RawTreeEntry<'a>,
        label: &'static str,
    ) -> Result<(), SparseMergeError> {
        if let Some((prev_name, prev_is_tree)) = self.prev {
            if gix::objs::tree::name_order(prev_name, prev_is_tree, entry.filename, entry.is_tree)
                != Ordering::Less
            {
                return Err(SparseMergeError::Other(format!(
                    "malformed {label}: entries are not strictly sorted at \"{}\"",
                    entry.filename
                )));
            }
        }
        self.prev = Some((entry.filename, entry.is_tree));
        if !self.seen_names.insert(entry.filename.as_bytes()) {
            return Err(SparseMergeError::Other(format!(
                "malformed {label}: duplicate entry name \"{}\"",
                entry.filename
            )));
        }
        Ok(())
    }
}

fn validate_raw_tree_structure(
    tree_data: &[u8],
    hash_kind: gix::hash::Kind,
    label: &'static str,
) -> Result<(), SparseMergeError> {
    let mut checker = RawTreeOrderChecker::default();
    for item in RawTreeIter::from_bytes(tree_data, hash_kind) {
        let entry = item.map_err(|e| SparseMergeError::Other(format!("decode {label}: {e}")))?;
        checker.check(entry, label)?;
    }
    Ok(())
}

fn next_raw_tree_entry<'a>(
    iter: &mut Option<RawTreeIter<'a>>,
    label: &'static str,
) -> Result<Option<RawTreeEntry<'a>>, SparseMergeError> {
    iter.as_mut()
        .and_then(Iterator::next)
        .transpose()
        .map_err(|e| SparseMergeError::Other(format!("decode {label}: {e}")))
}

struct TreeDiffWork {
    prefix: BString,
    before: Option<gix::ObjectId>,
    after: Option<gix::ObjectId>,
}

/// Walk differences between two Git trees using explicit heap traversal state,
/// skipping identical subtrees in `O(changed_files * tree_depth)` without
/// materializing a full index. Compares exact serialized mode tokens before any
/// equality shortcut and validates changed raw entries (including tree-only
/// changes and empty directories).
fn walk_tree_diff_entries<F>(
    repo: &gix::Repository,
    before_tree_id: gix::ObjectId,
    after_tree_id: gix::ObjectId,
    before_label: &'static str,
    after_label: &'static str,
    protect: gix::validate::path::component::Options,
    mut on_leaf_change: F,
) -> Result<(), SparseMergeError>
where
    F: FnMut(BString, Option<TreeEntry>, Option<TreeEntry>),
{
    if before_tree_id == after_tree_id {
        return Ok(());
    }

    let hash_kind = before_tree_id.kind();
    let mut worklist = vec![TreeDiffWork {
        prefix: BString::default(),
        before: Some(before_tree_id),
        after: Some(after_tree_id),
    }];

    while let Some(TreeDiffWork {
        prefix,
        before,
        after,
    }) = worklist.pop()
    {
        let before_data = match before {
            Some(id) => {
                let data = read_tree_bytes(repo, id, before_label)?;
                validate_raw_tree_structure(&data, hash_kind, before_label)?;
                Some(data)
            }
            None => None,
        };
        let after_data = match after {
            Some(id) => {
                let data = read_tree_bytes(repo, id, after_label)?;
                validate_raw_tree_structure(&data, hash_kind, after_label)?;
                Some(data)
            }
            None => None,
        };

        let mut lhs_iter = before_data
            .as_deref()
            .map(|b| RawTreeIter::from_bytes(b, hash_kind));
        let mut rhs_iter = after_data
            .as_deref()
            .map(|b| RawTreeIter::from_bytes(b, hash_kind));

        let mut lhs = next_raw_tree_entry(&mut lhs_iter, before_label)?;
        let mut rhs = next_raw_tree_entry(&mut rhs_iter, after_label)?;

        loop {
            match (lhs, rhs) {
                (Some(l), Some(r)) => {
                    match gix::objs::tree::name_order(l.filename, l.is_tree, r.filename, r.is_tree)
                    {
                        Ordering::Equal => {
                            if l.filename == r.filename
                                && l.oid == r.oid
                                && l.raw_mode == r.raw_mode
                            {
                                // Fast path: byte-for-byte identical entry (including identical subtrees).
                            } else {
                                let l_kind = validate_raw_tree_entry(l, prefix.as_bstr(), protect)?;
                                let r_kind = validate_raw_tree_entry(r, prefix.as_bstr(), protect)?;
                                debug_assert_eq!(l.filename, r.filename);
                                debug_assert_eq!(
                                    l_kind == EntryKind::Tree,
                                    r_kind == EntryKind::Tree
                                );
                                let child_path = join_entry_path(prefix.as_bstr(), l.filename);
                                if l_kind == EntryKind::Tree {
                                    worklist.push(TreeDiffWork {
                                        prefix: child_path,
                                        before: Some(l.oid.to_owned()),
                                        after: Some(r.oid.to_owned()),
                                    });
                                } else {
                                    on_leaf_change(
                                        child_path,
                                        Some(TreeEntry {
                                            id: l.oid.to_owned(),
                                            mode: index_mode_from_entry_kind(l_kind),
                                        }),
                                        Some(TreeEntry {
                                            id: r.oid.to_owned(),
                                            mode: index_mode_from_entry_kind(r_kind),
                                        }),
                                    );
                                }
                            }
                            lhs = next_raw_tree_entry(&mut lhs_iter, before_label)?;
                            rhs = next_raw_tree_entry(&mut rhs_iter, after_label)?;
                        }
                        Ordering::Less => {
                            let l_kind = validate_raw_tree_entry(l, prefix.as_bstr(), protect)?;
                            let child_path = join_entry_path(prefix.as_bstr(), l.filename);
                            if l_kind == EntryKind::Tree {
                                worklist.push(TreeDiffWork {
                                    prefix: child_path,
                                    before: Some(l.oid.to_owned()),
                                    after: None,
                                });
                            } else {
                                on_leaf_change(
                                    child_path,
                                    Some(TreeEntry {
                                        id: l.oid.to_owned(),
                                        mode: index_mode_from_entry_kind(l_kind),
                                    }),
                                    None,
                                );
                            }
                            lhs = next_raw_tree_entry(&mut lhs_iter, before_label)?;
                        }
                        Ordering::Greater => {
                            let r_kind = validate_raw_tree_entry(r, prefix.as_bstr(), protect)?;
                            let child_path = join_entry_path(prefix.as_bstr(), r.filename);
                            if r_kind == EntryKind::Tree {
                                worklist.push(TreeDiffWork {
                                    prefix: child_path,
                                    before: None,
                                    after: Some(r.oid.to_owned()),
                                });
                            } else {
                                on_leaf_change(
                                    child_path,
                                    None,
                                    Some(TreeEntry {
                                        id: r.oid.to_owned(),
                                        mode: index_mode_from_entry_kind(r_kind),
                                    }),
                                );
                            }
                            rhs = next_raw_tree_entry(&mut rhs_iter, after_label)?;
                        }
                    }
                }
                (Some(l), None) => {
                    let l_kind = validate_raw_tree_entry(l, prefix.as_bstr(), protect)?;
                    let child_path = join_entry_path(prefix.as_bstr(), l.filename);
                    if l_kind == EntryKind::Tree {
                        worklist.push(TreeDiffWork {
                            prefix: child_path,
                            before: Some(l.oid.to_owned()),
                            after: None,
                        });
                    } else {
                        on_leaf_change(
                            child_path,
                            Some(TreeEntry {
                                id: l.oid.to_owned(),
                                mode: index_mode_from_entry_kind(l_kind),
                            }),
                            None,
                        );
                    }
                    lhs = next_raw_tree_entry(&mut lhs_iter, before_label)?;
                }
                (None, Some(r)) => {
                    let r_kind = validate_raw_tree_entry(r, prefix.as_bstr(), protect)?;
                    let child_path = join_entry_path(prefix.as_bstr(), r.filename);
                    if r_kind == EntryKind::Tree {
                        worklist.push(TreeDiffWork {
                            prefix: child_path,
                            before: None,
                            after: Some(r.oid.to_owned()),
                        });
                    } else {
                        on_leaf_change(
                            child_path,
                            None,
                            Some(TreeEntry {
                                id: r.oid.to_owned(),
                                mode: index_mode_from_entry_kind(r_kind),
                            }),
                        );
                    }
                    rhs = next_raw_tree_entry(&mut rhs_iter, after_label)?;
                }
                (None, None) => break,
            }
        }
    }

    Ok(())
}

/// Diff two Git trees using explicit heap traversal state, skipping identical
/// subtrees in `O(changed_files * tree_depth)` without materializing a full
/// index. Validates raw entry names, serialized modes, and protected directory
/// components when visiting changed entries (including tree-only changes and
/// empty directories).
fn diff_tree_entries(
    repo: &gix::Repository,
    before_tree_id: gix::ObjectId,
    after_tree_id: gix::ObjectId,
    protect: gix::validate::path::component::Options,
) -> Result<BTreeMap<BString, TreeDiffEntry>, SparseMergeError> {
    let mut diff: BTreeMap<BString, TreeDiffEntry> = BTreeMap::new();
    walk_tree_diff_entries(
        repo,
        before_tree_id,
        after_tree_id,
        "baseline tree",
        "target tree",
        protect,
        |path, before, after| {
            let entry = diff.entry(path).or_default();
            if let Some(b) = before {
                entry.before = Some(b);
            }
            if let Some(a) = after {
                entry.after = Some(a);
            }
        },
    )?;
    diff.retain(|_, entry| entry.before != entry.after);
    Ok(diff)
}

/// Validate changed raw entries across the original three-way merge inputs
/// before `gix` diff/merge planning can normalize noncanonical modes, split
/// raw `/` filenames, drop empty protected directories, or re-sort entries.
/// Skips identical subtree OIDs without expanding a full index.
fn validate_three_way_merge_inputs(
    repo: &gix::Repository,
    trees: MergeTreeIds,
    protect: gix::validate::path::component::Options,
) -> Result<(), SparseMergeError> {
    walk_tree_diff_entries(
        repo,
        trees.base,
        trees.ours,
        "merge base tree",
        "HEAD tree",
        protect,
        |_, _, _| {},
    )?;
    if trees.theirs != trees.ours {
        walk_tree_diff_entries(
            repo,
            trees.base,
            trees.theirs,
            "merge base tree",
            "theirs tree",
            protect,
            |_, _, _| {},
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct DecodedTreeEntry {
    mode_start: usize,
    name_start: usize,
    name_len: usize,
    is_tree: bool,
}

impl DecodedTreeEntry {
    fn raw_mode<'a>(&self, raw: &'a [u8]) -> &'a [u8] {
        &raw[self.mode_start..self.name_start - 1]
    }

    fn name<'a>(&self, raw: &'a [u8]) -> &'a BStr {
        raw[self.name_start..self.name_start + self.name_len].as_bstr()
    }

    fn oid<'a>(&self, raw: &'a [u8], kind: gix::hash::Kind) -> &'a gix::hash::oid {
        let start = self.name_start + self.name_len + 1;
        let end = start + kind.len_in_bytes();
        gix::hash::oid::try_from_bytes(&raw[start..end])
            .expect("decoded entry oid slice has exact hash length")
    }

    fn as_raw<'a>(&self, raw: &'a [u8], kind: gix::hash::Kind) -> RawTreeEntry<'a> {
        RawTreeEntry {
            raw_mode: self.raw_mode(raw),
            is_tree: self.is_tree,
            filename: self.name(raw),
            oid: self.oid(raw, kind),
        }
    }
}

struct DecodedTree {
    raw: Vec<u8>,
    entries: Vec<DecodedTreeEntry>,
    /// Indices into `entries` for non-tree entries whose filename matches
    /// `.gitattributes` case-insensitively.
    gitattributes: Vec<usize>,
}

impl DecodedTree {
    fn decode(raw: Vec<u8>, kind: gix::hash::Kind) -> Result<(Self, usize), SparseMergeError> {
        let mut entries = Vec::new();
        let mut gitattributes = Vec::new();
        let mut decoded_entries = 0usize;
        let hash_len = kind.len_in_bytes();

        {
            let mut checker = RawTreeOrderChecker::default();
            let mut iter = RawTreeIter::from_bytes(&raw, kind);
            loop {
                let entry_start = iter.offset_to_next_entry(&raw);
                let Some(item) = iter.next() else {
                    break;
                };
                let entry =
                    item.map_err(|e| SparseMergeError::Other(format!("decode target tree: {e}")))?;
                decoded_entries += 1;
                checker.check(entry, "target tree")?;

                let mode_start = entry_start;
                let name_start = mode_start + entry.raw_mode.len() + 1;
                let name_len = entry.filename.len();
                debug_assert_eq!(&raw[mode_start..name_start - 1], entry.raw_mode);
                debug_assert_eq!(raw[name_start - 1], b' ');
                debug_assert_eq!(
                    &raw[name_start..name_start + name_len],
                    entry.filename.as_bytes()
                );
                debug_assert_eq!(raw[name_start + name_len], 0);
                debug_assert_eq!(
                    &raw[name_start + name_len + 1..name_start + name_len + 1 + hash_len],
                    entry.oid.as_bytes()
                );

                let idx = entries.len();
                if !entry.is_tree && entry.filename.eq_ignore_ascii_case(b".gitattributes") {
                    gitattributes.push(idx);
                }
                entries.push(DecodedTreeEntry {
                    mode_start,
                    name_start,
                    name_len,
                    is_tree: entry.is_tree,
                });
            }
        }

        Ok((
            Self {
                raw,
                entries,
                gitattributes,
            },
            decoded_entries,
        ))
    }

    fn find(
        &self,
        name: &BStr,
        want_tree: bool,
        kind: gix::hash::Kind,
    ) -> (Option<RawTreeEntry<'_>>, usize) {
        let mut comparisons = 0usize;
        let found = self
            .entries
            .binary_search_by(|entry| {
                comparisons += 1;
                gix::objs::tree::name_order(entry.name(&self.raw), entry.is_tree, name, want_tree)
            })
            .ok()
            .and_then(|idx| {
                let entry = self.entries[idx];
                if entry.name(&self.raw) == name && entry.is_tree == want_tree {
                    Some(entry.as_raw(&self.raw, kind))
                } else {
                    None
                }
            });
        (found, comparisons)
    }
}

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TreeLookupStats {
    tree_reads: usize,
    decoded_entries: usize,
    lookup_comparisons: usize,
}

/// On-demand cached directory reader for a single target tree.
/// Reads and decodes each visited tree object ID once (iteratively, without
/// call-stack recursion) and reuses binary-searchable decoded entries across
/// logical directories sharing the same tree OID, while preserving
/// path-specific resolution, validation, and diagnostics for leaf, subtree,
/// and `.gitattributes` lookups.
struct TreeLookupCache<'repo> {
    repo: &'repo gix::Repository,
    root_id: gix::ObjectId,
    protect: gix::validate::path::component::Options,
    /// Logical directory path -> validated tree object ID (`None` when the
    /// directory does not exist or an ancestor is a non-tree).
    dir_oids: HashMap<BString, Option<gix::ObjectId>>,
    /// Tree object ID -> decoded raw bytes and binary-searchable entry table,
    /// shared across all logical directory paths referencing the same OID.
    trees: HashMap<gix::ObjectId, DecodedTree>,
    #[cfg(test)]
    stats: TreeLookupStats,
}

impl<'repo> TreeLookupCache<'repo> {
    fn new(
        repo: &'repo gix::Repository,
        root_id: gix::ObjectId,
        protect: gix::validate::path::component::Options,
    ) -> Self {
        Self {
            repo,
            root_id,
            protect,
            dir_oids: HashMap::new(),
            trees: HashMap::new(),
            #[cfg(test)]
            stats: TreeLookupStats::default(),
        }
    }

    #[cfg(test)]
    fn record_tree_decode(&mut self, decoded_entries: usize) {
        self.stats.tree_reads += 1;
        self.stats.decoded_entries += decoded_entries;
    }

    #[cfg(not(test))]
    fn record_tree_decode(&mut self, _decoded_entries: usize) {}

    #[cfg(test)]
    fn record_lookup_comparisons(&mut self, comparisons: usize) {
        self.stats.lookup_comparisons += comparisons;
    }

    #[cfg(not(test))]
    fn record_lookup_comparisons(&mut self, _comparisons: usize) {}

    fn ensure_tree_decoded(
        &mut self,
        oid: gix::ObjectId,
        read_label: &'static str,
    ) -> Result<(), SparseMergeError> {
        if self.trees.contains_key(&oid) {
            return Ok(());
        }
        let kind = self.root_id.kind();
        let raw = read_tree_bytes(self.repo, oid, read_label)?;
        let (decoded, decoded_entries) = DecodedTree::decode(raw, kind)?;
        self.record_tree_decode(decoded_entries);
        self.trees.insert(oid, decoded);
        Ok(())
    }

    fn dir_entries(&mut self, dir: &BStr) -> Result<Option<&DecodedTree>, SparseMergeError> {
        if !self.dir_oids.contains_key(dir) {
            let mut missing: Vec<&BStr> = Vec::new();
            let mut cur = dir;
            while !self.dir_oids.contains_key(cur) {
                missing.push(cur);
                if cur.is_empty() {
                    break;
                }
                cur = match cur.rfind_byte(b'/') {
                    Some(pos) => cur[..pos].as_bstr(),
                    None => BStr::new(b""),
                };
            }

            let kind = self.root_id.kind();
            while let Some(prefix) = missing.pop() {
                let resolved_oid = if prefix.is_empty() {
                    self.ensure_tree_decoded(self.root_id, "target tree")?;
                    Some(self.root_id)
                } else {
                    let (parent, name) = match prefix.rfind_byte(b'/') {
                        Some(pos) => (prefix[..pos].as_bstr(), prefix[pos + 1..].as_bstr()),
                        None => (BStr::new(b""), prefix),
                    };
                    let (child_oid, comparisons) = if let Some(parent_tree) = self
                        .dir_oids
                        .get(parent)
                        .copied()
                        .flatten()
                        .and_then(|oid| self.trees.get(&oid))
                    {
                        let (raw_entry, comparisons) = parent_tree.find(name, true, kind);
                        let validated = match raw_entry {
                            Some(entry) => {
                                let entry_kind =
                                    validate_raw_tree_entry(entry, parent, self.protect)?;
                                debug_assert_eq!(entry_kind, EntryKind::Tree);
                                Some(entry.oid.to_owned())
                            }
                            None => None,
                        };
                        (validated, comparisons)
                    } else {
                        (None, 0)
                    };
                    self.record_lookup_comparisons(comparisons);
                    if let Some(oid) = child_oid {
                        self.ensure_tree_decoded(oid, "target subtree")?;
                    }
                    child_oid
                };
                self.dir_oids.insert(prefix.to_owned(), resolved_oid);
            }
        }
        Ok(self
            .dir_oids
            .get(dir)
            .copied()
            .flatten()
            .and_then(|oid| self.trees.get(&oid)))
    }

    fn lookup_leaf(&mut self, path: &BStr) -> Result<Option<TreeEntry>, SparseMergeError> {
        let kind = self.root_id.kind();
        let protect = self.protect;
        let (parent, name) = match path.rfind_byte(b'/') {
            Some(pos) => (path[..pos].as_bstr(), path[pos + 1..].as_bstr()),
            None => (BStr::new(b""), path),
        };
        let (validated, comparisons) = {
            let Some(parent_dir) = self.dir_entries(parent)? else {
                return Ok(None);
            };
            let (raw_entry, comparisons) = parent_dir.find(name, false, kind);
            let validated = match raw_entry {
                Some(entry) => {
                    let entry_kind = validate_raw_tree_entry(entry, parent, protect)?;
                    Some(TreeEntry {
                        id: entry.oid.to_owned(),
                        mode: index_mode_from_entry_kind(entry_kind),
                    })
                }
                None => None,
            };
            (validated, comparisons)
        };
        self.record_lookup_comparisons(comparisons);
        Ok(validated)
    }

    /// Build a minimal synthetic index containing only `.gitattributes` blobs
    /// from the ancestor directories of `paths` in this tree.
    fn build_attr_index<'p>(
        &mut self,
        paths: impl IntoIterator<Item = &'p BStr>,
        ignore_case: bool,
    ) -> Result<gix::index::State, SparseMergeError> {
        let mut visited_dirs: HashSet<BString> = HashSet::new();
        let mut attr_index = gix::index::State::new(self.repo.object_hash());
        let kind = self.root_id.kind();
        let protect = self.protect;

        for path in paths {
            let mut dir = match path.rfind_byte(b'/') {
                Some(pos) => &path[..pos],
                None => &[][..],
            };
            loop {
                let dir_bstr = dir.as_bstr();
                if !visited_dirs.insert(dir_bstr.to_owned()) {
                    break;
                }
                if let Some(decoded_dir) = self.dir_entries(dir_bstr)? {
                    for &idx in &decoded_dir.gitattributes {
                        let raw_entry = decoded_dir.entries[idx].as_raw(&decoded_dir.raw, kind);
                        if !ignore_case && raw_entry.filename != b".gitattributes" {
                            continue;
                        }
                        let entry_kind = validate_raw_tree_entry(raw_entry, dir_bstr, protect)?;
                        if entry_kind == EntryKind::Blob {
                            let attr_path = join_entry_path(dir_bstr, raw_entry.filename);
                            attr_index.dangerously_push_entry(
                                Stat::default(),
                                raw_entry.oid.to_owned(),
                                Flags::empty(),
                                Mode::FILE,
                                attr_path.as_bstr(),
                            );
                        }
                    }
                }
                if dir.is_empty() {
                    break;
                }
                dir = match dir.rfind_byte(b'/') {
                    Some(pos) => &dir[..pos],
                    None => &[][..],
                };
            }
        }

        attr_index.sort_entries();
        Ok(attr_index)
    }
}

/// Iterate the union of already-sorted `current_index` (unconflicted entries)
/// and already-sorted `tree_diff` in exact byte-lexicographical path order.
fn for_each_merged_index_and_diff<F>(
    current_index: &gix::index::State,
    tree_diff: &BTreeMap<BString, TreeDiffEntry>,
    mut f: F,
) -> Result<(), SparseMergeError>
where
    F: FnMut(
        &BStr,
        Option<&gix::index::Entry>,
        Option<TreeDiffEntry>,
    ) -> Result<(), SparseMergeError>,
{
    let cur_entries = current_index.entries();
    let mut cur_idx = 0usize;
    let mut diff_iter = tree_diff.iter().peekable();

    loop {
        while cur_idx < cur_entries.len()
            && cur_entries[cur_idx].stage() != gix::index::entry::Stage::Unconflicted
        {
            cur_idx += 1;
        }
        match (cur_entries.get(cur_idx), diff_iter.peek()) {
            (Some(c), Some((d_path, d_entry))) => {
                let c_path = c.path(current_index);
                match c_path.cmp(d_path.as_bstr()) {
                    Ordering::Less => {
                        f(c_path, Some(c), None)?;
                        cur_idx += 1;
                    }
                    Ordering::Equal => {
                        let d = **d_entry;
                        f(c_path, Some(c), Some(d))?;
                        cur_idx += 1;
                        diff_iter.next();
                    }
                    Ordering::Greater => {
                        let (path, d) = (d_path.as_bstr(), **d_entry);
                        f(path, None, Some(d))?;
                        diff_iter.next();
                    }
                }
            }
            (Some(c), None) => {
                f(c.path(current_index), Some(c), None)?;
                cur_idx += 1;
            }
            (None, Some((d_path, d_entry))) => {
                let (path, d) = (d_path.as_bstr(), **d_entry);
                f(path, None, Some(d))?;
                diff_iter.next();
            }
            (None, None) => break,
        }
    }
    Ok(())
}

/// Sparse-aware in-memory merge (Slice 3).
///
/// Key properties:
/// 1. Runs all merge planning inside `repo.clone().with_object_memory()` — ZERO
///    writes and ZERO freshening to the real ODB on failure!
/// 2. Refuses configured external merge drivers (including `merge.default`,
///    builtin-name shadowing `text`/`binary`/`union`, and renamed paths) WITHOUT
///    a process-global mutex and WITHOUT falling back to text merge!
/// 3. Refuses conflicts anywhere (including outside sparse selection), staged
///    conflicts, dirty/untracked/ignored worktree files, and external filters
///    BEFORE touching `MERGE_HEAD`, the real ODB, the index, or the worktree!
/// 4. Preserves sparse omissions (`SKIP_WORKTREE`) and `ASSUME_VALID` flags on
///    untouched entries, and handles case-only renames under `core.ignoreCase`.
pub fn merge_clean_into_index(
    opened: &OpenedRepository,
    their_commit_id: gix::ObjectId,
) -> Result<gix::ObjectId, SparseMergeError> {
    let workdir = opened
        .work_dir
        .as_deref()
        .ok_or_else(|| SparseMergeError::Other("merge requires a worktree".to_string()))?;

    let head_commit = opened
        .repo
        .head_commit()
        .map_err(|e| SparseMergeError::Other(format!("read HEAD commit: {e}")))?;
    let our_commit_id = head_commit.id;
    let our_tree_id = head_commit
        .tree_id()
        .map_err(|e| SparseMergeError::Other(format!("read HEAD tree: {e}")))?
        .detach();
    let their_tree_id = opened
        .repo
        .find_commit(their_commit_id)
        .map_err(|e| SparseMergeError::Other(format!("read theirs commit: {e}")))?
        .tree_id()
        .map_err(|e| SparseMergeError::Other(format!("read theirs tree: {e}")))?
        .detach();

    // Validate index format before opening so split/sparse/unknown extensions fail closed.
    validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())
        .map_err(SparseMergeError::Other)?;
    // Load fresh on-disk index (exact-case byte-ordered in gix!).
    let current_index = opened
        .repo
        .open_index()
        .map_err(|e| SparseMergeError::Other(format!("open index: {e}")))?;
    if index_has_conflicts(&current_index) {
        return Err(SparseMergeError::Other(
            "checkout requires an index without conflicts".to_string(),
        ));
    }

    // In-memory ODB quarantine: `with_object_memory()` intercepts ALL writes
    // in RAM and forwards reads to the real ODB (loose/packed/alternates)
    // without EVER writing or freshening a single object on disk!
    let mut mem_repo = opened.repo.clone();
    mem_repo.objects.enable_object_memory();

    let bases = mem_repo
        .merge_bases_many(our_commit_id, &[their_commit_id])
        .map_err(|e| SparseMergeError::Other(format!("resolve merge base: {e}")))?;
    let base_tree_id = match bases.as_slice() {
        [] => gix::ObjectId::empty_tree(mem_repo.object_hash()),
        [base] => mem_repo
            .find_commit(base.detach())
            .map_err(|e| SparseMergeError::Other(format!("read merge base: {e}")))?
            .tree_id()
            .map_err(|e| SparseMergeError::Other(format!("read merge base tree: {e}")))?
            .detach(),
        _ => return Err(SparseMergeError::MultipleMergeBases),
    };

    let protect = protect_options_from_records(&opened.effective_records)?;
    let merge_trees = MergeTreeIds {
        base: base_tree_id,
        ours: our_tree_id,
        theirs: their_tree_id,
    };

    // 0. Validate changed raw entries in the original three-way inputs BEFORE
    //    `gix` diff/merge planning can normalize noncanonical modes, split raw
    //    '/' filenames, drop empty protected directories, or re-sort entries.
    validate_three_way_merge_inputs(&mem_repo, merge_trees, protect)?;

    let mut tree_opts: gix_merge::tree::Options = mem_repo
        .tree_merge_options()
        .map_err(|e| SparseMergeError::Other(format!("read merge options: {e}")))?
        .into();
    tree_opts.fail_on_conflict = Some(gix_merge::tree::TreatAsUnresolved::git());

    // 1. Preflight external merge drivers on every 3-way touched path (including
    //    renames!) BEFORE running `gix_merge::tree`, using the exact rewrite
    //    settings from `tree_merge_options()` (`merge.renames` / `merge.renameLimit`).
    let external_merge_drivers = configured_external_merge_drivers(&opened.effective_records);
    let default_driver = last_string(&opened.effective_records, "merge.default");
    if !external_merge_drivers.is_empty() {
        preflight_external_merge_drivers(
            &mem_repo,
            &opened.info_rules,
            merge_trees,
            &current_index,
            &external_merge_drivers,
            default_driver.as_deref(),
            tree_opts.rewrites,
        )?;
    }

    // 2. Run 3-way merge strictly in memory with ZERO external merge drivers and
    //    ZERO external filter drivers!
    let filter_opts = safe_filter_options_from_records(&opened.effective_records)
        .map_err(SparseMergeError::Other)?;
    let attrs_prepared = build_attributes_stack(
        &mem_repo,
        &opened.info_rules,
        &current_index,
        AttrSource::IdMapping,
    )
    .map_err(|e| SparseMergeError::Other(format!("load merge attributes: {e}")))?;
    let diff_prepared = build_attributes_stack(
        &mem_repo,
        &opened.info_rules,
        &current_index,
        AttrSource::IdMapping,
    )
    .map_err(|e| SparseMergeError::Other(format!("load diff attributes: {e}")))?;
    let merge_objects = attrs_prepared.objects(&mem_repo);
    let filter_pipe =
        gix_filter::Pipeline::new(Default::default(), mem_repo.object_hash(), filter_opts);
    let merge_pipe =
        gix_merge::blob::Pipeline::new(Default::default(), filter_pipe, Default::default());
    let mut blob_merge = gix_merge::blob::Platform::new(
        merge_pipe,
        gix_merge::blob::pipeline::Mode::ToGit,
        attrs_prepared.stack,
        Vec::new(), // Hard guarantee: NEVER spawn external merge drivers!
        gix_merge::blob::platform::Options {
            default_driver: default_driver
                .as_deref()
                .filter(|d| matches!(*d, "text" | "binary" | "union"))
                .map(BString::from),
        },
    );

    let mut diff_cache = gix::diff::resource_cache(
        &mem_repo,
        gix::diff::blob::pipeline::Mode::ToGit,
        diff_prepared.stack,
        Default::default(),
    )
    .map_err(|e| SparseMergeError::Other(format!("init diff cache: {e}")))?;

    let mut newly_written_blobs: Vec<(gix::ObjectId, Vec<u8>)> = Vec::new();
    let outcome = gix_merge::tree(
        &base_tree_id,
        &our_tree_id,
        &their_tree_id,
        Labels {
            ancestor: Some("base".into()),
            current: Some("ours".into()),
            other: Some("theirs".into()),
        },
        &merge_objects,
        |buf| {
            let id = ObjWrite::write_buf(&mem_repo, gix::objs::Kind::Blob, buf)?;
            newly_written_blobs.push((id, buf.to_vec()));
            Ok(id)
        },
        &mut Default::default(),
        &mut diff_cache,
        &mut blob_merge,
        gix_merge::tree::Context::default(),
        tree_opts,
    )
    .map_err(|e| SparseMergeError::Other(format!("plan sparse merge: {e}")))?;

    // Check staged conflicts BEFORE reporting merge conflicts.
    if outcome.has_unresolved_conflicts(gix_merge::tree::TreatAsUnresolved::git()) {
        // Still check if current index has staged conflicts vs baseline first.
        check_staged_vs_baseline(&mem_repo, our_tree_id, &current_index, None, protect)?;
        return Err(SparseMergeError::Conflict);
    }

    let mut editor = outcome.tree;
    let mut newly_written_trees: Vec<(gix::ObjectId, Vec<u8>)> = Vec::new();
    let merged_tree_id = editor
        .write(|tree| -> Result<gix::ObjectId, String> {
            use gix::objs::WriteTo;
            let mut raw = Vec::new();
            tree.write_to(&mut raw).map_err(|e| e.to_string())?;
            let id = ObjWrite::write_buf(&mem_repo, gix::objs::Kind::Tree, &raw)
                .map_err(|e| e.to_string())?;
            newly_written_trees.push((id, raw));
            Ok(id)
        })
        .map_err(|e| SparseMergeError::Other(format!("write in-memory merged tree: {e}")))?;

    // 3. Plan sparse merge (exact-case diff, staged check, dirty worktree check,
    //    external filter & working-tree-encoding validation ONLY on selected files!).
    let plan = plan_sparse_transition(
        opened,
        &mem_repo,
        workdir,
        our_tree_id,
        merged_tree_id,
        &current_index,
        true,
    )?;

    // Preflight that MERGE_HEAD is not already a symlink, FIFO, or directory
    // before persisting merged objects into the real ODB. The actual write in
    // step 4(b) still uses `open_regular_truncate` (`O_NOFOLLOW | O_NONBLOCK` +
    // `fstat`) so concurrent swaps cannot bypass regular-file verification.
    let merge_head_path = opened.git_dir.join("MERGE_HEAD");
    if let Ok(meta) = fs::symlink_metadata(&merge_head_path) {
        if !meta.file_type().is_file() {
            return Err(SparseMergeError::Other(format!(
                "write MERGE_HEAD: {}",
                SafeFsError::NotRegularFile
            )));
        }
    }

    // 4. COMMIT PHASE: All preflight checks succeeded!
    //    a) Persist newly merged blobs AND newly created trees from RAM into the real ODB.
    for (expected_id, data) in &newly_written_blobs {
        if opened
            .repo
            .try_find_object(*expected_id)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?
            .is_none()
        {
            let written = opened
                .repo
                .write_blob(data)
                .map_err(|e| SparseMergeError::Other(format!("persist merged blob: {e}")))?
                .detach();
            debug_assert_eq!(written, *expected_id);
        }
    }
    for (expected_id, raw_tree) in &newly_written_trees {
        if opened
            .repo
            .try_find_object(*expected_id)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?
            .is_none()
        {
            let written = ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Tree, raw_tree)
                .map_err(|e| SparseMergeError::Other(format!("persist merged tree: {e}")))?;
            debug_assert_eq!(written, *expected_id);
        }
    }
    //    b) Write MERGE_HEAD fail-closed (`O_NOFOLLOW | O_NONBLOCK` + `fstat`).
    let mut merge_head = open_regular_truncate(&merge_head_path, 0o644)
        .map_err(|e| SparseMergeError::Other(format!("write MERGE_HEAD: {e}")))?;
    merge_head
        .write_all(format!("{their_commit_id}\n").as_bytes())
        .map_err(|e| SparseMergeError::Other(format!("write MERGE_HEAD: {e}")))?;

    //    c) Apply worktree updates + write updated index preserving sparse flags!
    apply_sparse_plan(opened, workdir, &current_index, &plan)?;

    Ok(merged_tree_id)
}

/// Sparse-aware clean checkout between two trees (also exercised by sparse transition tests).
pub fn sparse_checkout_trees(
    opened: &OpenedRepository,
    base_tree_id: gix::ObjectId,
    target_tree_id: gix::ObjectId,
) -> Result<(), SparseMergeError> {
    let workdir = opened
        .work_dir
        .as_deref()
        .ok_or_else(|| SparseMergeError::Other("checkout requires a worktree".to_string()))?;
    validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())
        .map_err(SparseMergeError::Other)?;
    let current_index = opened
        .repo
        .open_index()
        .map_err(|e| SparseMergeError::Other(format!("open index: {e}")))?;
    if index_has_conflicts(&current_index) {
        return Err(SparseMergeError::Other(
            "checkout requires an index without conflicts".to_string(),
        ));
    }

    let plan = plan_sparse_transition(
        opened,
        &opened.repo,
        workdir,
        base_tree_id,
        target_tree_id,
        &current_index,
        false,
    )?;
    apply_sparse_plan(opened, workdir, &current_index, &plan)
}

#[derive(Debug, Clone, Copy)]
struct MergeTreeIds {
    base: gix::ObjectId,
    ours: gix::ObjectId,
    theirs: gix::ObjectId,
}

#[derive(Debug, Default)]
struct TreeSideChanges {
    /// Changes to paths present in the base tree (`Modification` or non-copy
    /// `Rewrite`): `source_location -> (dest_location, blob_id)`.
    base_changes: HashMap<BString, (BString, gix::ObjectId)>,
    /// Newly added paths (including copy rewrites, which `gix_merge::tree`
    /// treats as additions): `location -> blob_id`.
    additions: HashMap<BString, gix::ObjectId>,
}

impl TreeSideChanges {
    fn record_change(&mut self, change: gix::object::tree::diff::ChangeDetached) {
        use gix::object::tree::diff::ChangeDetached;
        match change {
            ChangeDetached::Addition {
                location,
                entry_mode,
                id,
                ..
            } if entry_mode.is_blob() => {
                self.additions.insert(location, id);
            }
            ChangeDetached::Modification {
                location,
                entry_mode,
                id,
                ..
            } if entry_mode.is_blob() => {
                self.base_changes.insert(location.clone(), (location, id));
            }
            ChangeDetached::Rewrite {
                source_location,
                location,
                entry_mode,
                id,
                copy,
                ..
            } if entry_mode.is_blob() => {
                if copy {
                    self.additions.insert(location, id);
                } else {
                    self.base_changes.insert(source_location, (location, id));
                }
            }
            _ => {}
        }
    }

    fn destinations(&self) -> impl Iterator<Item = (&BStr, gix::ObjectId)> {
        self.base_changes
            .values()
            .map(|(dest, id)| (dest.as_bstr(), *id))
            .chain(
                self.additions
                    .iter()
                    .map(|(dest, id)| (dest.as_bstr(), *id)),
            )
    }
}

fn collect_three_way_paths(
    our_changes: &TreeSideChanges,
    their_changes: &TreeSideChanges,
) -> BTreeSet<BString> {
    let mut three_way_paths: BTreeSet<BString> = BTreeSet::new();

    // Match changes originating from the same base path (modifications and renames).
    for (src, (ours_dest, ours_id)) in &our_changes.base_changes {
        if let Some((theirs_dest, theirs_id)) = their_changes.base_changes.get(src) {
            if ours_id != theirs_id {
                // Attribute path follows the rename destination (matching Git).
                // If both sides renamed to different destinations, check both.
                if ours_dest != src && theirs_dest != src && ours_dest != theirs_dest {
                    three_way_paths.insert(ours_dest.clone());
                    three_way_paths.insert(theirs_dest.clone());
                } else {
                    let attr_path = if theirs_dest != src {
                        theirs_dest
                    } else {
                        ours_dest
                    };
                    three_way_paths.insert(attr_path.clone());
                }
            }
        }
    }

    // Also check collisions at identical destination paths across both base
    // changes and additions (add/add, rename/add, copy/add, rename/rename-2to1).
    let mut our_dests: HashMap<&BStr, Vec<gix::ObjectId>> = HashMap::new();
    for (dest, id) in our_changes.destinations() {
        our_dests.entry(dest).or_default().push(id);
    }
    for (theirs_dest, theirs_id) in their_changes.destinations() {
        if let Some(ours_ids) = our_dests.get(theirs_dest) {
            if ours_ids.iter().any(|ours_id| *ours_id != theirs_id) {
                three_way_paths.insert(theirs_dest.to_owned());
            }
        }
    }

    three_way_paths
}

/// Preflight external merge drivers for all paths modified by BOTH sides
/// (including renames detected by `gix-diff`'s rewrite tracker!).
fn preflight_external_merge_drivers(
    mem_repo: &gix::Repository,
    info_rules: &ValidatedInfoRules,
    trees: MergeTreeIds,
    current_index: &gix::index::State,
    external_drivers: &HashSet<String>,
    default_driver: Option<&str>,
    rewrites: Option<gix::diff::Rewrites>,
) -> Result<(), SparseMergeError> {
    let base_tree = mem_repo
        .find_tree(trees.base)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?;
    let our_tree = mem_repo
        .find_tree(trees.ours)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?;
    let their_tree = mem_repo
        .find_tree(trees.theirs)
        .map_err(|e| SparseMergeError::Other(e.to_string()))?;

    // Collect base-path changes and additions for both sides using the exact
    // rewrite configuration from `tree_merge_options()`.
    let our_changes = collect_tree_changes_with_renames(
        mem_repo,
        info_rules,
        current_index,
        &base_tree,
        &our_tree,
        rewrites,
    )?;
    let their_changes = collect_tree_changes_with_renames(
        mem_repo,
        info_rules,
        current_index,
        &base_tree,
        &their_tree,
        rewrites,
    )?;

    // Build attribute stack over our tree (with nested .gitattributes!) AND check
    // destination paths where BOTH sides touched the same base/dest file.
    let mut prepared =
        build_attributes_stack(mem_repo, info_rules, current_index, AttrSource::IdMapping)
            .map_err(SparseMergeError::Other)?;
    let objects = prepared.objects(mem_repo);
    let mut attr_out = prepared.stack.selected_attribute_matches(["merge"]);

    let three_way_paths = collect_three_way_paths(&our_changes, &their_changes);

    for path in three_way_paths {
        let entry = prepared
            .stack
            .at_entry(path.as_bstr(), Some(EntryKind::Blob.into()), &objects)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        entry.matching_attributes(&mut attr_out);
        let merge_attr = attr_out.iter_selected().next();
        let chosen_external: Option<String> = match merge_attr.map(|m| m.assignment.state) {
            // Boolean `merge` or `-merge` ALWAYS selects native builtin, NEVER external driver!
            Some(attrs::StateRef::Set) | Some(attrs::StateRef::Unset) => None,
            // Explicit `merge=<name>` selects external driver if `merge.<name>.driver` is configured
            // (even if `<name>` is `text`, `binary`, or `union`!).
            Some(attrs::StateRef::Value(v)) => {
                let name = v.as_bstr().to_str_lossy().into_owned();
                external_drivers.contains(&name).then_some(name)
            }
            // Unspecified: uses `merge.default` if configured as an external driver.
            Some(attrs::StateRef::Unspecified) | None => default_driver
                .filter(|d| external_drivers.contains(*d))
                .map(ToOwned::to_owned),
        };
        if let Some(driver) = chosen_external {
            return Err(SparseMergeError::ExternalMergeDriver {
                path: path.to_str_lossy().into_owned(),
                driver,
            });
        }
    }
    Ok(())
}

fn collect_tree_changes_with_renames(
    repo: &gix::Repository,
    info_rules: &ValidatedInfoRules,
    attr_index: &gix::index::State,
    from: &gix::Tree<'_>,
    to: &gix::Tree<'_>,
    rewrites: Option<gix::diff::Rewrites>,
) -> Result<TreeSideChanges, SparseMergeError> {
    let mut changes = TreeSideChanges::default();
    let prepared = build_attributes_stack(repo, info_rules, attr_index, AttrSource::IdMapping)
        .map_err(SparseMergeError::Other)?;
    let objects = prepared.objects(repo);
    let mut diff_cache = gix::diff::resource_cache(
        repo,
        gix::diff::blob::pipeline::Mode::ToGit,
        prepared.stack,
        Default::default(),
    )
    .map_err(|e| SparseMergeError::Other(e.to_string()))?;
    gix::diff::tree_with_rewrites(
        gix::objs::TreeRefIter::from_bytes(&from.data, from.id.kind()),
        gix::objs::TreeRefIter::from_bytes(&to.data, to.id.kind()),
        &mut diff_cache,
        &mut Default::default(),
        &objects,
        |change| -> gix::Result<gix::diff::tree_with_rewrites::Action> {
            changes.record_change(change.into_owned());
            Ok(std::ops::ControlFlow::Continue(()))
        },
        gix::diff::tree_with_rewrites::Options {
            location: Some(gix::diff::tree::recorder::Location::Path),
            rewrites,
        },
    )
    .map_err(|e| SparseMergeError::Other(e.to_string()))?;
    Ok(changes)
}

#[derive(Debug)]
struct SparseUpdate {
    path: BString,
    omitted: bool,
    next: Option<TreeEntry>,
    current: Option<TreeEntry>,
}

struct SparsePlan {
    updates: Vec<SparseUpdate>,
    /// Indices into `updates` requiring a worktree deletion or write.
    selected: Vec<usize>,
    /// Indices into `updates` where a clean directory must be cleared before writing.
    replace_dirs: Vec<usize>,
    /// Minimal synthetic index holding only `.gitattributes` entries from ancestor
    /// directories of selected regular files in the target tree.
    after_attr_index: gix::index::State,
    /// Whether at least one selected regular file will be materialized to disk.
    has_regular_writes: bool,
    #[cfg(test)]
    lookup_stats: TreeLookupStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorktreePathState {
    Absent,
    Present,
    CleanDirToReplace,
}

/// Given a path where `current_index` differs from `baseline_tree`, return `true`
/// iff `tree_diff` is present and `current_entry` matches the target (`after`) entry.
fn staged_change_matches_after(
    path: &BStr,
    current_entry: Option<TreeEntry>,
    tree_diff: Option<&BTreeMap<BString, TreeDiffEntry>>,
) -> bool {
    let Some(diff) = tree_diff else {
        return false;
    };
    let Some(entry) = diff.get(path) else {
        return false;
    };
    entry.after == current_entry
}

struct BaselineTreeFrame {
    tree_data: Vec<u8>,
    offset: usize,
    prefix_len: usize,
}

/// Stream-compare `baseline_tree_id` directly against the already-sorted
/// `current_index` using explicit heap DFS state (no call-stack recursion)
/// without calling `index_from_tree` or building any maps.
/// Git tree DFS pre-order matches exact byte-lexicographical index path order.
fn check_staged_vs_baseline(
    repo: &gix::Repository,
    baseline_tree_id: gix::ObjectId,
    current_index: &gix::index::State,
    tree_diff: Option<&BTreeMap<BString, TreeDiffEntry>>,
    protect: gix::validate::path::component::Options,
) -> Result<(), SparseMergeError> {
    let hash_kind = baseline_tree_id.kind();
    let entries = current_index.entries();
    let mut cursor = 0usize;
    let mut path_buf = BString::default();

    let root_data = read_tree_bytes(repo, baseline_tree_id, "baseline tree")?;
    validate_raw_tree_structure(&root_data, hash_kind, "baseline tree")?;
    let mut stack = vec![BaselineTreeFrame {
        tree_data: root_data,
        offset: 0,
        prefix_len: 0,
    }];

    while let Some(frame) = stack.last_mut() {
        path_buf.truncate(frame.prefix_len);
        let mut iter = RawTreeIter::from_bytes(&frame.tree_data[frame.offset..], hash_kind);
        let Some(item) = iter.next() else {
            stack.pop();
            continue;
        };
        let entry =
            item.map_err(|e| SparseMergeError::Other(format!("decode baseline tree: {e}")))?;
        frame.offset = iter.offset_to_next_entry(&frame.tree_data);

        let entry_kind = validate_raw_tree_entry(entry, path_buf.as_bstr(), protect)?;

        if frame.prefix_len > 0 {
            path_buf.push(b'/');
        }
        path_buf.extend_from_slice(entry.filename);

        if entry_kind == EntryKind::Tree {
            let child_id = entry.oid.to_owned();
            let child_prefix_len = path_buf.len();
            let child_data = read_tree_bytes(repo, child_id, "baseline tree")?;
            validate_raw_tree_structure(&child_data, hash_kind, "baseline tree")?;
            stack.push(BaselineTreeFrame {
                tree_data: child_data,
                offset: 0,
                prefix_len: child_prefix_len,
            });
        } else {
            let b_entry = TreeEntry {
                id: entry.oid.to_owned(),
                mode: index_mode_from_entry_kind(entry_kind),
            };
            let b_path = path_buf.as_bstr();
            let mut matched = false;

            while cursor < entries.len() {
                let c = &entries[cursor];
                if c.stage() != gix::index::entry::Stage::Unconflicted {
                    cursor += 1;
                    continue;
                }
                let c_path = c.path(current_index);
                match c_path.cmp(b_path) {
                    Ordering::Less => {
                        cursor += 1;
                        let c_entry = TreeEntry {
                            id: c.id,
                            mode: c.mode,
                        };
                        if !staged_change_matches_after(c_path, Some(c_entry), tree_diff) {
                            return Err(SparseMergeError::StagedConflict(
                                c_path.to_str_lossy().into_owned(),
                            ));
                        }
                    }
                    Ordering::Equal => {
                        cursor += 1;
                        matched = true;
                        let c_entry = TreeEntry {
                            id: c.id,
                            mode: c.mode,
                        };
                        if b_entry != c_entry
                            && !staged_change_matches_after(b_path, Some(c_entry), tree_diff)
                        {
                            return Err(SparseMergeError::StagedConflict(
                                b_path.to_str_lossy().into_owned(),
                            ));
                        }
                        break;
                    }
                    Ordering::Greater => break,
                }
            }

            if !matched && !staged_change_matches_after(b_path, None, tree_diff) {
                return Err(SparseMergeError::StagedConflict(
                    b_path.to_str_lossy().into_owned(),
                ));
            }
        }
    }

    while cursor < entries.len() {
        let c = &entries[cursor];
        cursor += 1;
        if c.stage() != gix::index::entry::Stage::Unconflicted {
            continue;
        }
        let c_path = c.path(current_index);
        let c_entry = TreeEntry {
            id: c.id,
            mode: c.mode,
        };
        if !staged_change_matches_after(c_path, Some(c_entry), tree_diff) {
            return Err(SparseMergeError::StagedConflict(
                c_path.to_str_lossy().into_owned(),
            ));
        }
    }

    Ok(())
}

/// Lazily resolves case-only rename aliases on case-insensitive filesystems
/// without eagerly cloning the full index into a lowercase map.
struct CaseRenameLookup<'a, 'repo> {
    updates: &'a [SparseUpdate],
    current_index: &'a gix::index::State,
    tree_diff: &'a BTreeMap<BString, TreeDiffEntry>,
    after_tree_cache: &'a mut TreeLookupCache<'repo>,
    is_merge: bool,
    deleted_by_lower: Option<HashMap<String, Vec<(BString, TreeEntry)>>>,
}

impl<'a, 'repo> CaseRenameLookup<'a, 'repo> {
    fn new(
        updates: &'a [SparseUpdate],
        current_index: &'a gix::index::State,
        tree_diff: &'a BTreeMap<BString, TreeDiffEntry>,
        after_tree_cache: &'a mut TreeLookupCache<'repo>,
        is_merge: bool,
    ) -> Self {
        Self {
            updates,
            current_index,
            tree_diff,
            after_tree_cache,
            is_merge,
            deleted_by_lower: None,
        }
    }

    fn find_inode_alias(
        &mut self,
        workdir: &Path,
        path: &BStr,
        dev: u64,
        ino: u64,
        scheduled_deletes: &HashSet<&[u8]>,
    ) -> Result<Option<(BString, TreeEntry)>, SparseMergeError> {
        let lower = path.to_str_lossy().to_lowercase();
        let deleted_by_lower = self.deleted_by_lower.get_or_insert_with(|| {
            let mut map: HashMap<String, Vec<(BString, TreeEntry)>> = HashMap::new();
            for u in self.updates {
                if u.next.is_none() {
                    if let Some(cur) = u.current {
                        map.entry(u.path.to_str_lossy().to_lowercase())
                            .or_default()
                            .push((u.path.clone(), cur));
                    }
                }
            }
            map
        });
        if let Some(cands) = deleted_by_lower.get(&lower) {
            for (cand_path, cand_entry) in cands {
                if cand_path.as_bstr() == path {
                    continue;
                }
                if let Ok(Some(cand_leaf)) =
                    inspect_worktree_entry(workdir, cand_path.as_bytes(), scheduled_deletes)
                {
                    let cand_stat = cand_leaf.stat();
                    if cand_stat.dev == dev && cand_stat.ino == ino {
                        return Ok(Some((cand_path.clone(), *cand_entry)));
                    }
                }
            }
        }
        // For non-merge checkouts, a path present in `current_index` but absent
        // from both `before` and `after` (staged addition) won't appear in
        // `updates`. Check `current_index` only on this rare fallback path.
        if !self.is_merge {
            for entry in self.current_index.entries() {
                if entry.stage() != gix::index::entry::Stage::Unconflicted {
                    continue;
                }
                let cand_path = entry.path(self.current_index);
                if cand_path == path || self.tree_diff.contains_key(cand_path) {
                    continue;
                }
                if cand_path.to_str_lossy().to_lowercase() != lower {
                    continue;
                }
                if self.after_tree_cache.lookup_leaf(cand_path)?.is_some() {
                    continue;
                }
                if let Ok(Some(cand_leaf)) =
                    inspect_worktree_entry(workdir, cand_path.as_bytes(), scheduled_deletes)
                {
                    let cand_stat = cand_leaf.stat();
                    if cand_stat.dev == dev && cand_stat.ino == ino {
                        return Ok(Some((
                            cand_path.to_owned(),
                            TreeEntry {
                                id: entry.id,
                                mode: entry.mode,
                            },
                        )));
                    }
                }
            }
        }
        Ok(None)
    }
}

fn plan_sparse_transition(
    opened: &OpenedRepository,
    eval_repo: &gix::Repository,
    workdir: &Path,
    before_tree_id: gix::ObjectId,
    after_tree_id: gix::ObjectId,
    current_index: &gix::index::State,
    is_merge: bool,
) -> Result<SparsePlan, SparseMergeError> {
    let policy = read_sparse_policy(opened)?;
    let protect = protect_options_from_records(&opened.effective_records)?;
    let tree_diff = diff_tree_entries(eval_repo, before_tree_id, after_tree_id, protect)?;

    if is_merge {
        check_staged_vs_baseline(
            eval_repo,
            before_tree_id,
            current_index,
            Some(&tree_diff),
            protect,
        )?;
    }

    let filemode = last_bool(&opened.effective_records, "core.filemode", true)
        .map_err(SparseMergeError::Other)?;
    let symlinks = last_bool(&opened.effective_records, "core.symlinks", true)
        .map_err(SparseMergeError::Other)?;
    let external_filters = configured_external_filters(&opened.effective_records);
    let filter_opts = safe_filter_options_from_records(&opened.effective_records)
        .map_err(SparseMergeError::Other)?;

    let mut after_tree_cache = TreeLookupCache::new(eval_repo, after_tree_id, protect);
    let mut updates: Vec<SparseUpdate> = Vec::new();

    // Pass 1 (in-memory only): identify all changed/transitioning paths,
    // validate repository-relative path syntax, and check staged conflicts.
    if !policy.enabled {
        // When sparse-checkout is disabled, `omitted == was_omitted` for every
        // unchanged path, so only paths changed by `tree_diff` need inspection.
        for (path, d) in &tree_diff {
            let cur = current_index
                .entry_by_path(path.as_bstr())
                .filter(|e| e.stage() == gix::index::entry::Stage::Unconflicted);
            let cur_snap = cur.map(|c| TreeEntry {
                id: c.id,
                mode: c.mode,
            });
            let omitted = cur.is_some_and(|e| e.flags.contains(Flags::SKIP_WORKTREE));

            validate_path_components(
                path.as_bstr(),
                d.after.or(d.before).map(|e| e.mode),
                protect,
            )?;

            if d.before != cur_snap && d.after != cur_snap {
                return Err(SparseMergeError::StagedConflict(
                    path.to_str_lossy().into_owned(),
                ));
            }

            updates.push(SparseUpdate {
                path: path.clone(),
                omitted,
                next: d.after,
                current: cur_snap,
            });
        }
    } else {
        // Sparse-checkout enabled: evaluate sparse patterns over the sorted
        // union of `current_index` and `tree_diff` without `index_from_tree`,
        // `index_to_map`, or `all_paths: BTreeSet`.
        let mut probe = gix::index::State::new(current_index.object_hash());
        for_each_merged_index_and_diff(current_index, &tree_diff, |path, cur, diff| {
            if let Some(d) = diff {
                if let Some(a) = d.after {
                    probe.dangerously_push_entry(
                        Stat::default(),
                        a.id,
                        Flags::empty(),
                        a.mode,
                        path,
                    );
                }
            } else if let Some(c) = cur {
                probe.dangerously_push_entry(Stat::default(), c.id, Flags::empty(), c.mode, path);
            }
            Ok(())
        })?;

        let case = if policy.ignore_case {
            gix::glob::pattern::Case::Fold
        } else {
            gix::glob::pattern::Case::Sensitive
        };
        gix::worktree::sparse::apply_patterns(
            &mut probe,
            &policy.patterns,
            &policy.source_path,
            policy.cone,
            case,
        )
        .map_err(|e| SparseMergeError::Other(format!("evaluate sparse patterns: {e}")))?;

        let probe_entries = probe.entries();
        let mut probe_idx = 0usize;
        for_each_merged_index_and_diff(current_index, &tree_diff, |path, cur, diff| {
            let cur_snap = cur.map(|c| TreeEntry {
                id: c.id,
                mode: c.mode,
            });
            let was_omitted = cur.is_some_and(|e| e.flags.contains(Flags::SKIP_WORKTREE));
            if let Some(d) = diff {
                let omitted = if d.after.is_some() {
                    let o = probe_entries[probe_idx]
                        .flags
                        .contains(Flags::SKIP_WORKTREE);
                    probe_idx += 1;
                    o
                } else {
                    false
                };
                validate_path_components(path, d.after.or(d.before).map(|e| e.mode), protect)?;
                if d.before != cur_snap && d.after != cur_snap {
                    return Err(SparseMergeError::StagedConflict(
                        path.to_str_lossy().into_owned(),
                    ));
                }
                updates.push(SparseUpdate {
                    path: path.to_owned(),
                    omitted,
                    next: d.after,
                    current: cur_snap,
                });
            } else if let Some(c) = cur {
                let omitted = probe_entries[probe_idx]
                    .flags
                    .contains(Flags::SKIP_WORKTREE);
                probe_idx += 1;
                if omitted != was_omitted {
                    if let Some(a_entry) = after_tree_cache.lookup_leaf(path)? {
                        validate_path_components(path, Some(a_entry.mode), protect)?;
                        if Some(a_entry) != cur_snap {
                            return Err(SparseMergeError::StagedConflict(
                                path.to_str_lossy().into_owned(),
                            ));
                        }
                        updates.push(SparseUpdate {
                            path: path.to_owned(),
                            omitted,
                            next: Some(a_entry),
                            current: Some(TreeEntry {
                                id: c.id,
                                mode: c.mode,
                            }),
                        });
                    }
                }
            }
            Ok(())
        })?;
        debug_assert_eq!(probe_idx, probe_entries.len());
    }

    // Refuse symlinked (or non-directory) parent components for any planned
    // filesystem operation unless that exact prefix is a tracked entry
    // scheduled for deletion in step 1. Run this BEFORE
    // `check_worktree_path_clean` touches disk so symlinked parents inside the
    // worktree are never traversed or read.
    let scheduled_deletes: HashSet<&[u8]> = updates
        .iter()
        .filter(|u| (u.omitted || u.next.is_none()) && u.current.is_some())
        .map(|u| u.path.as_bytes())
        .collect();
    for u in &updates {
        check_no_symlinked_parents(workdir, u.path.as_bytes(), &scheduled_deletes)
            .map_err(SparseMergeError::Other)?;
    }

    let mut cur_attr_stack: Option<PreparedAttributesStack> = None;
    let mut pipeline =
        gix_filter::Pipeline::new(Default::default(), eval_repo.object_hash(), filter_opts);
    let mut selected: Vec<usize> = Vec::new();
    let mut replace_dirs: Vec<usize> = Vec::new();
    let mut smudge_indices: Vec<usize> = Vec::new();

    // Pass 2: inspect worktree paths via directory-FD-anchored `*at` calls
    // (preventing parent-symlink TOCTOU between preflight and reads).
    {
        let mut case_renames = CaseRenameLookup::new(
            &updates,
            current_index,
            &tree_diff,
            &mut after_tree_cache,
            is_merge,
        );
        for (idx, u) in updates.iter().enumerate() {
            let state = check_worktree_path_clean(
                eval_repo,
                &opened.info_rules,
                workdir,
                u.path.as_bstr(),
                u.current,
                u.next.is_some(),
                filemode,
                symlinks,
                &scheduled_deletes,
                &mut case_renames,
                &external_filters,
                current_index,
                &mut cur_attr_stack,
                &mut pipeline,
            )?;
            let present = state == WorktreePathState::Present;

            if !u.omitted || present {
                selected.push(idx);
            }
            if state == WorktreePathState::CleanDirToReplace && !u.omitted && u.next.is_some() {
                replace_dirs.push(idx);
            }
            if !u.omitted {
                if let Some(next_entry) = u.next {
                    if next_entry.mode == Mode::FILE || next_entry.mode == Mode::FILE_EXECUTABLE {
                        smudge_indices.push(idx);
                    }
                }
            }
        }
    }

    // Validate smudge filters and working-tree-encoding ONLY on non-omitted regular files!
    // Omitted files with unknown encodings MUST NOT block checkout/merge!
    let has_regular_writes = !smudge_indices.is_empty();
    let after_attr_index = if has_regular_writes {
        after_tree_cache.build_attr_index(
            smudge_indices
                .iter()
                .map(|&idx| updates[idx].path.as_bstr()),
            policy.ignore_case,
        )?
    } else {
        gix::index::State::new(eval_repo.object_hash())
    };

    if has_regular_writes {
        let mut after_prepared = build_attributes_stack(
            eval_repo,
            &opened.info_rules,
            &after_attr_index,
            AttrSource::IdMapping,
        )
        .map_err(SparseMergeError::Other)?;
        let after_objects = after_prepared.objects(eval_repo);
        let mut attr_out = after_prepared.stack.selected_attribute_matches(["filter"]);
        for &idx in &smudge_indices {
            let path = updates[idx].path.as_bstr();
            let blob_id = updates[idx]
                .next
                .expect("smudge_indices only contains entries with next")
                .id;
            let entry = after_prepared
                .stack
                .at_entry(path, Some(EntryKind::Blob.into()), &after_objects)
                .map_err(|e| SparseMergeError::Other(e.to_string()))?;
            entry.matching_attributes(&mut attr_out);
            if let Some(m) = attr_out.iter_selected().next() {
                if let attrs::StateRef::Value(v) = m.assignment.state {
                    let driver = v.as_bstr().to_str_lossy();
                    if let Some(ops) = external_filters.get(driver.as_ref()) {
                        if ops.contains("smudge") || ops.contains("process") {
                            return Err(SparseMergeError::ExternalFilter {
                                path: path.to_str_lossy().into_owned(),
                                driver: driver.into_owned(),
                            });
                        }
                    }
                }
            }
            let blob = eval_repo
                .find_blob(blob_id)
                .map_err(|e| SparseMergeError::Other(e.to_string()))?;
            let converted = pipeline
                .convert_to_worktree(
                    &blob.data,
                    path,
                    &mut |p, out| {
                        if let Ok(e) = after_prepared.stack.at_entry(
                            p,
                            Some(EntryKind::Blob.into()),
                            &after_objects,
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
                .map_err(|e| {
                    SparseMergeError::Other(format!(
                        "encoding/smudge preflight failed for '{}': {e}",
                        path
                    ))
                })?;
            if let gix_filter::pipeline::convert::ToWorktreeOutcome::Process(
                gix_filter::driver::apply::MaybeDelayed::Immediate(mut s),
            ) = converted
            {
                let mut sink = Vec::new();
                s.read_to_end(&mut sink).map_err(|e| {
                    SparseMergeError::Other(format!("encoding preflight '{}': {e}", path))
                })?;
            }
        }
    }

    Ok(SparsePlan {
        updates,
        selected,
        replace_dirs,
        after_attr_index,
        has_regular_writes,
        #[cfg(test)]
        lookup_stats: after_tree_cache.stats,
    })
}

#[allow(clippy::too_many_arguments)]
fn check_worktree_path_clean(
    eval_repo: &gix::Repository,
    info_rules: &ValidatedInfoRules,
    workdir: &Path,
    path: &BStr,
    current_entry: Option<TreeEntry>,
    has_next: bool,
    filemode: bool,
    symlinks: bool,
    scheduled_deletes: &HashSet<&[u8]>,
    case_renames: &mut CaseRenameLookup<'_, '_>,
    external_filters: &HashMap<String, HashSet<String>>,
    current_index: &gix::index::State,
    attr_stack: &mut Option<PreparedAttributesStack>,
    pipeline: &mut gix_filter::Pipeline,
) -> Result<WorktreePathState, SparseMergeError> {
    let Some(leaf) = inspect_worktree_entry(workdir, path.as_bytes(), scheduled_deletes)
        .map_err(SparseMergeError::Other)?
    else {
        return Ok(WorktreePathState::Absent);
    };
    let stat = leaf.stat();

    let Some(entry) = current_entry else {
        // Directory-to-file transition: allow an existing directory when every
        // file inside it (recursively, without following symlinks) is tracked
        // and scheduled for deletion.
        if has_next && stat.kind == WorktreeEntryKind::Dir {
            match leaf
                .check_dir_only_scheduled_deletes(path.as_bytes(), scheduled_deletes)
                .map_err(|e| SparseMergeError::Other(e.to_string()))?
            {
                DirCleanliness::Clean => return Ok(WorktreePathState::CleanDirToReplace),
                DirCleanliness::Dirty(dirty_path) => {
                    return Err(SparseMergeError::DirtyWorktree(format!(
                        "checkout would overwrite untracked or ignored path \"{}\"",
                        String::from_utf8_lossy(&dirty_path)
                    )));
                }
            }
        }
        // Untracked path exists on disk! Check for case-only rename alias first.
        if has_next && stat.kind != WorktreeEntryKind::Dir {
            if let Some((cand_path, cand_entry)) = case_renames.find_inode_alias(
                workdir,
                path,
                stat.dev,
                stat.ino,
                scheduled_deletes,
            )? {
                return check_worktree_path_clean(
                    eval_repo,
                    info_rules,
                    workdir,
                    cand_path.as_bstr(),
                    Some(cand_entry),
                    false,
                    filemode,
                    symlinks,
                    scheduled_deletes,
                    case_renames,
                    external_filters,
                    current_index,
                    attr_stack,
                    pipeline,
                );
            }
        }
        return Err(SparseMergeError::DirtyWorktree(format!(
            "checkout would overwrite untracked or ignored path \"{}\"",
            path
        )));
    };

    if entry.mode == Mode::COMMIT && stat.kind == WorktreeEntryKind::Dir {
        let is_empty = leaf.is_empty_dir().map_err(|e| {
            let raw = e.raw_os_error().unwrap_or(0);
            if raw == libc::ELOOP || raw == libc::ENOTDIR {
                SparseMergeError::DirtyWorktree(format!(
                    "checkout would overwrite changed file type at \"{}\"",
                    path
                ))
            } else {
                SparseMergeError::Other(e.to_string())
            }
        })?;
        if !is_empty {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite non-empty submodule directory \"{}\"",
                path
            )));
        }
        return Ok(WorktreePathState::Present);
    }

    if entry.mode == Mode::SYMLINK && stat.kind == WorktreeEntryKind::Symlink {
        let target_bytes = leaf.read_link().map_err(|e| {
            if e.raw_os_error() == Some(libc::EINVAL) {
                SparseMergeError::DirtyWorktree(format!(
                    "checkout would overwrite changed file type at \"{}\"",
                    path
                ))
            } else {
                SparseMergeError::Other(e.to_string())
            }
        })?;
        let id = gix::objs::compute_hash(
            eval_repo.object_hash(),
            gix::objs::Kind::Blob,
            &target_bytes,
        )
        .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        if id != entry.id {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite dirty path \"{}\"",
                path
            )));
        }
        return Ok(WorktreePathState::Present);
    }

    if entry.mode == Mode::SYMLINK && !symlinks && stat.kind == WorktreeEntryKind::File {
        // When `core.symlinks = false`, Git materializes symlinks as plain
        // regular files containing raw target bytes without clean filters or
        // executable-bit checks.
        let (mut file, opened_meta) = leaf.open_regular_file().map_err(|e| match e {
            SafeFsError::NotRegularFile => SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite changed file type at \"{}\"",
                path
            )),
            other => SparseMergeError::Other(other.to_string()),
        })?;
        let mut raw = Vec::with_capacity(opened_meta.len().min(4 << 20) as usize);
        file.read_to_end(&mut raw)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        let id = gix::objs::compute_hash(eval_repo.object_hash(), gix::objs::Kind::Blob, &raw)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        if id != entry.id {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite dirty path \"{}\"",
                path
            )));
        }
        return Ok(WorktreePathState::Present);
    }

    if (entry.mode == Mode::FILE || entry.mode == Mode::FILE_EXECUTABLE)
        && stat.kind == WorktreeEntryKind::File
    {
        // Lazily build attribute stack for current_index only when inspecting a regular file.
        let prepared = match attr_stack {
            Some(stack) => stack,
            slot @ None => {
                let built = build_attributes_stack(
                    eval_repo,
                    info_rules,
                    current_index,
                    AttrSource::IdMapping,
                )
                .map_err(SparseMergeError::Other)?;
                slot.insert(built)
            }
        };
        let objects = prepared.objects(eval_repo);

        // Refuse external clean/process filters on this path.
        let mut attr_out = prepared.stack.selected_attribute_matches(["filter"]);
        let platform = prepared
            .stack
            .at_entry(path, Some(EntryKind::Blob.into()), &objects)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        platform.matching_attributes(&mut attr_out);
        if let Some(m) = attr_out.iter_selected().next() {
            if let attrs::StateRef::Value(v) = m.assignment.state {
                let driver = v.as_bstr().to_str_lossy();
                if let Some(ops) = external_filters.get(driver.as_ref()) {
                    if ops.contains("clean") || ops.contains("process") {
                        return Err(SparseMergeError::ExternalFilter {
                            path: path.to_str_lossy().into_owned(),
                            driver: driver.into_owned(),
                        });
                    }
                }
            }
        }

        // Single-open parent-FD-anchored O_NOFOLLOW | O_NONBLOCK read!
        let (mut file, opened_meta) = leaf.open_regular_file().map_err(|e| match e {
            SafeFsError::NotRegularFile => SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite changed file type at \"{}\"",
                path
            )),
            other => SparseMergeError::Other(other.to_string()),
        })?;
        if filemode && ((opened_meta.mode() & 0o111 != 0) != (entry.mode == Mode::FILE_EXECUTABLE))
        {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite dirty mode at \"{}\"",
                path
            )));
        }
        let mut raw = Vec::with_capacity(opened_meta.len().min(4 << 20) as usize);
        file.read_to_end(&mut raw)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;

        // Clean through gix-filter (native CRLF + working-tree-encoding) and hash!
        let rel_os =
            gix::path::from_bstr(path).map_err(|e| SparseMergeError::Other(e.to_string()))?;
        let mut cleaned = Vec::new();
        let outcome = pipeline
            .convert_to_git(
                std::io::Cursor::new(raw.as_slice()),
                rel_os.as_ref(),
                &mut |p, out| {
                    if let Ok(e) =
                        prepared
                            .stack
                            .at_entry(p, Some(EntryKind::Blob.into()), &objects)
                    {
                        e.matching_attributes(out);
                    }
                },
                &mut |_buf| Ok(None),
            )
            .map_err(|e| {
                SparseMergeError::Other(format!("clean sparse content '{}': {e}", path))
            })?;
        match outcome {
            gix_filter::pipeline::convert::ToGitOutcome::Unchanged(_) => {
                cleaned = raw;
            }
            gix_filter::pipeline::convert::ToGitOutcome::Buffer(b) => {
                cleaned.extend_from_slice(b);
            }
            gix_filter::pipeline::convert::ToGitOutcome::Process(mut s) => {
                s.read_to_end(&mut cleaned)
                    .map_err(|e| SparseMergeError::Other(e.to_string()))?;
            }
        }
        let id = gix::objs::compute_hash(eval_repo.object_hash(), gix::objs::Kind::Blob, &cleaned)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        if id != entry.id {
            return Err(SparseMergeError::DirtyWorktree(format!(
                "checkout would overwrite dirty path \"{}\"",
                path
            )));
        }
        return Ok(WorktreePathState::Present);
    }

    Err(SparseMergeError::DirtyWorktree(format!(
        "checkout would overwrite changed file type at \"{}\"",
        path
    )))
}

fn apply_sparse_plan(
    opened: &OpenedRepository,
    workdir: &Path,
    current_index: &gix::index::State,
    plan: &SparsePlan,
) -> Result<(), SparseMergeError> {
    validate_index_format_file(&opened.repo.index_path(), opened.repo.object_hash())
        .map_err(SparseMergeError::Other)?;
    let filemode = last_bool(&opened.effective_records, "core.filemode", true)
        .map_err(SparseMergeError::Other)?;
    let symlinks = last_bool(&opened.effective_records, "core.symlinks", true)
        .map_err(SparseMergeError::Other)?;
    let mut attr_prepared = if plan.has_regular_writes {
        Some(
            build_attributes_stack(
                &opened.repo,
                &opened.info_rules,
                &plan.after_attr_index,
                AttrSource::IdMapping,
            )
            .map_err(SparseMergeError::Other)?,
        )
    } else {
        None
    };
    let mut pipeline = if plan.has_regular_writes {
        let filter_opts = safe_filter_options_from_records(&opened.effective_records)
            .map_err(SparseMergeError::Other)?;
        Some(gix_filter::Pipeline::new(
            Default::default(),
            opened.repo.object_hash(),
            filter_opts,
        ))
    } else {
        None
    };

    // 1. Delete removed or newly contracted files BEFORE writing new/case-renamed files!
    for &idx in &plan.selected {
        let u = &plan.updates[idx];
        if u.omitted || u.next.is_none() {
            let removed = remove_worktree_entry(workdir, u.path.as_bytes())
                .map_err(SparseMergeError::Other)?;
            if removed {
                prune_empty_parents(workdir, u.path.as_bytes());
            }
        }
    }

    // 1b. Clear any remaining empty directory trees at paths transitioning from
    //     a directory to a file, symlink, or submodule (for example, nested
    //     empty subdirectories or directories left behind when deleted tracked
    //     files were already absent from disk).
    for &idx in &plan.replace_dirs {
        remove_worktree_empty_dir_tree(workdir, plan.updates[idx].path.as_bytes())
            .map_err(SparseMergeError::Other)?;
    }

    // 2. Write selected (non-omitted) target files to worktree!
    let mut buf = Vec::new();
    for &idx in &plan.selected {
        let u = &plan.updates[idx];
        if u.omitted {
            continue;
        }
        let Some(target) = u.next else {
            continue;
        };
        let path = &u.path;
        if target.mode == Mode::COMMIT {
            ensure_worktree_empty_dir(workdir, path.as_bytes(), true)
                .map_err(SparseMergeError::Other)?;
            continue;
        }
        let blob = opened
            .repo
            .find_blob(target.id)
            .map_err(|e| SparseMergeError::Other(e.to_string()))?;
        if target.mode == Mode::SYMLINK {
            if symlinks {
                write_worktree_symlink(workdir, path.as_bytes(), &blob.data, true)
                    .map_err(SparseMergeError::Other)?;
            } else {
                let perm = if filemode { Some(0o644) } else { None };
                write_worktree_file(workdir, path.as_bytes(), &blob.data, true, perm)
                    .map_err(SparseMergeError::Other)?;
            }
        } else {
            let attr_prepared = attr_prepared
                .as_mut()
                .expect("has_regular_writes must be true for regular file writes");
            let attr_objects = attr_prepared.objects(&opened.repo);
            let pipeline = pipeline
                .as_mut()
                .expect("has_regular_writes must be true for regular file writes");
            buf.clear();
            let converted = pipeline
                .convert_to_worktree(
                    &blob.data,
                    path.as_bstr(),
                    &mut |p, out| {
                        if let Ok(e) = attr_prepared.stack.at_entry(
                            p,
                            Some(EntryKind::Blob.into()),
                            &attr_objects,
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
                .map_err(|e| SparseMergeError::Other(e.to_string()))?;
            match converted {
                gix_filter::pipeline::convert::ToWorktreeOutcome::Unchanged(d) => {
                    buf.extend_from_slice(d)
                }
                gix_filter::pipeline::convert::ToWorktreeOutcome::Buffer(d) => {
                    buf.extend_from_slice(d)
                }
                gix_filter::pipeline::convert::ToWorktreeOutcome::Process(
                    gix_filter::driver::apply::MaybeDelayed::Immediate(mut s),
                ) => {
                    s.read_to_end(&mut buf)
                        .map_err(|e| SparseMergeError::Other(e.to_string()))?;
                }
                gix_filter::pipeline::convert::ToWorktreeOutcome::Process(
                    gix_filter::driver::apply::MaybeDelayed::Delayed(_),
                ) => {
                    return Err(SparseMergeError::Other(format!(
                        "unexpected delayed filter for '{}'",
                        path
                    )));
                }
            }
            let perm = if filemode {
                Some(if target.mode == Mode::FILE_EXECUTABLE {
                    0o755
                } else {
                    0o644
                })
            } else {
                None
            };
            write_worktree_file(workdir, path.as_bytes(), &buf, true, perm)
                .map_err(SparseMergeError::Other)?;
        }
    }

    // 3. Build and write updated exact-case index directly by two-pointer merging
    //    the already-sorted `current_index` and sorted `plan.updates`, preserving
    //    ASSUME_VALID, SKIP_WORKTREE, and untouched Stat metadata without cloning
    //    the index into maps or re-sorting.
    let mut next_state = gix::index::State::new(opened.repo.object_hash());
    let cur_entries = current_index.entries();
    let mut cur_idx = 0usize;
    let mut upd_idx = 0usize;
    let push_update = |state: &mut gix::index::State, upd: &SparseUpdate| {
        if let Some(next_entry) = upd.next {
            let mut flags = Flags::empty();
            if upd.omitted {
                flags |= Flags::SKIP_WORKTREE | Flags::EXTENDED;
            }
            state.dangerously_push_entry(
                Stat::default(),
                next_entry.id,
                flags,
                next_entry.mode,
                upd.path.as_bstr(),
            );
        }
    };

    loop {
        while cur_idx < cur_entries.len()
            && cur_entries[cur_idx].stage() != gix::index::entry::Stage::Unconflicted
        {
            cur_idx += 1;
        }
        match (cur_entries.get(cur_idx), plan.updates.get(upd_idx)) {
            (Some(c), Some(upd)) => {
                let c_path = c.path(current_index);
                match c_path.cmp(upd.path.as_bstr()) {
                    Ordering::Less => {
                        next_state.dangerously_push_entry(c.stat, c.id, c.flags, c.mode, c_path);
                        cur_idx += 1;
                    }
                    Ordering::Equal => {
                        push_update(&mut next_state, upd);
                        cur_idx += 1;
                        upd_idx += 1;
                    }
                    Ordering::Greater => {
                        push_update(&mut next_state, upd);
                        upd_idx += 1;
                    }
                }
            }
            (Some(c), None) => {
                next_state.dangerously_push_entry(
                    c.stat,
                    c.id,
                    c.flags,
                    c.mode,
                    c.path(current_index),
                );
                cur_idx += 1;
            }
            (None, Some(upd)) => {
                push_update(&mut next_state, upd);
                upd_idx += 1;
            }
            (None, None) => break,
        }
    }
    debug_assert!(
        next_state
            .entries()
            .windows(2)
            .all(|w| w[0].path(&next_state) < w[1].path(&next_state)),
        "merged index state must remain strictly sorted"
    );

    let index_path = opened.git_dir.join("index");
    let mut index_file = gix::index::File::from_state(next_state, index_path);
    index_file
        .write(Default::default(), Default::default())
        .map_err(|e| SparseMergeError::Other(format!("write sparse index: {e}")))?;
    Ok(())
}

fn prune_empty_parents(root: &Path, rel_path: &[u8]) {
    let mut cur = rel_path;
    while let Some(slash) = cur.iter().rposition(|&b| b == b'/') {
        cur = &cur[..slash];
        if cur.is_empty() {
            break;
        }
        match remove_worktree_empty_dir(root, cur) {
            Ok(true) => continue,
            Ok(false) | Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn prune_empty_parents_prunes_empty_dirs_and_never_traverses_symlinks() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("wt");
        let outside = tmp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(outside.join("b")).unwrap();

        // 1. Prunes nested empty parent directories up to (but not including) root.
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        prune_empty_parents(&root, b"a/b/c/file.txt");
        assert!(root.is_dir());
        assert!(!root.join("a").exists());

        // 2. Stops at non-empty ancestor directory.
        fs::create_dir_all(root.join("keep/sub/deep")).unwrap();
        fs::write(root.join("keep/stay.txt"), b"stay").unwrap();
        prune_empty_parents(&root, b"keep/sub/deep/removed.txt");
        assert!(!root.join("keep/sub").exists());
        assert!(root.join("keep/stay.txt").is_file());

        // 3. Swapped ancestor symlink: refuses to traverse `a` and leaves outside/b intact.
        symlink(&outside, root.join("a")).unwrap();
        prune_empty_parents(&root, b"a/b/removed.txt");
        assert!(outside.join("b").is_dir());
        assert!(
            fs::symlink_metadata(root.join("a"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // 4. Swapped leaf parent symlink: refuses AT_REMOVEDIR on symlink without
        //    unlinking the symlink or removing the target directory.
        fs::create_dir_all(root.join("real")).unwrap();
        symlink(outside.join("b"), root.join("real/sym")).unwrap();
        prune_empty_parents(&root, b"real/sym/removed.txt");
        assert!(outside.join("b").is_dir());
        assert!(
            fs::symlink_metadata(root.join("real/sym"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(root.join("real").is_dir());
    }

    #[test]
    fn collect_three_way_paths_preserves_simultaneous_rename_and_addition() {
        use gix::object::tree::diff::ChangeDetached;
        use gix::objs::tree::EntryMode;

        let blob_mode = EntryMode::from(EntryKind::Blob);
        let id = |byte: u8| {
            let mut bytes = [0u8; 20];
            bytes[19] = byte;
            gix::ObjectId::Sha1(bytes)
        };

        let make_rename = || ChangeDetached::Rewrite {
            source_location: BString::from("a"),
            source_entry_mode: blob_mode,
            source_relation: None,
            source_id: id(1),
            entry_mode: blob_mode,
            id: id(2),
            location: BString::from("b"),
            relation: None,
            similarity: None,
            copy: false,
        };
        let make_add_a = || ChangeDetached::Addition {
            location: BString::from("a"),
            relation: None,
            entry_mode: blob_mode,
            id: id(3),
        };
        let make_mod_a = |oid: gix::ObjectId| ChangeDetached::Modification {
            location: BString::from("a"),
            previous_entry_mode: blob_mode,
            previous_id: id(1),
            entry_mode: blob_mode,
            id: oid,
        };

        // 1. Simultaneous rename `a -> b` + add `a` in EITHER emission order
        //    preserves both `a` and `b` when the other side modifies `a`.
        for reverse in [false, true] {
            let mut ours = TreeSideChanges::default();
            ours.record_change(make_mod_a(id(4)));

            let mut theirs = TreeSideChanges::default();
            if reverse {
                theirs.record_change(make_add_a());
                theirs.record_change(make_rename());
            } else {
                theirs.record_change(make_rename());
                theirs.record_change(make_add_a());
            }

            let paths = collect_three_way_paths(&ours, &theirs);
            assert_eq!(
                paths,
                BTreeSet::from([BString::from("a"), BString::from("b")]),
                "reverse={reverse}: both renamed dest `b` and added `a` must be checked"
            );
        }

        // 2. Copy rewrite `a -> b` (`copy: true`) alongside `Modification("a")`
        //    preserves both `a` (base modification) and `b` (addition) regardless
        //    of emission order.
        for reverse in [false, true] {
            let mut ours = TreeSideChanges::default();
            ours.record_change(make_mod_a(id(4)));
            ours.record_change(ChangeDetached::Addition {
                location: BString::from("b"),
                relation: None,
                entry_mode: blob_mode,
                id: id(5),
            });

            let mut theirs = TreeSideChanges::default();
            let copy_b = ChangeDetached::Rewrite {
                source_location: BString::from("a"),
                source_entry_mode: blob_mode,
                source_relation: None,
                source_id: id(1),
                entry_mode: blob_mode,
                id: id(6),
                location: BString::from("b"),
                relation: None,
                similarity: None,
                copy: true,
            };
            let mod_a = make_mod_a(id(7));
            if reverse {
                theirs.record_change(mod_a);
                theirs.record_change(copy_b);
            } else {
                theirs.record_change(copy_b);
                theirs.record_change(mod_a);
            }

            let paths = collect_three_way_paths(&ours, &theirs);
            assert_eq!(
                paths,
                BTreeSet::from([BString::from("a"), BString::from("b")]),
                "reverse={reverse}: copy rewrite must not collide with modification of source `a`"
            );
        }

        // 3. Rename/rename (1-to-2) checks both rename destinations.
        let mut ours = TreeSideChanges::default();
        ours.record_change(make_rename());
        let mut theirs = TreeSideChanges::default();
        theirs.record_change(ChangeDetached::Rewrite {
            source_location: BString::from("a"),
            source_entry_mode: blob_mode,
            source_relation: None,
            source_id: id(1),
            entry_mode: blob_mode,
            id: id(8),
            location: BString::from("c"),
            relation: None,
            similarity: None,
            copy: false,
        });
        assert_eq!(
            collect_three_way_paths(&ours, &theirs),
            BTreeSet::from([BString::from("b"), BString::from("c")])
        );
    }

    fn test_env(home: &Path) -> crate::discovery::DiscoveryEnv {
        crate::discovery::DiscoveryEnv {
            home: Some(home.to_path_buf()),
            xdg_config_home: Some(home.join(".config")),
            git_config_global: Some(std::path::PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..crate::discovery::DiscoveryEnv::default()
        }
    }

    fn write_raw_tree(
        repo: &gix::Repository,
        mut entries: Vec<gix::objs::tree::Entry>,
    ) -> gix::ObjectId {
        use gix::objs::WriteTo;
        entries.sort_by(|a, b| {
            gix::objs::tree::name_order(
                a.filename.as_bstr(),
                a.mode.is_tree(),
                b.filename.as_bstr(),
                b.mode.is_tree(),
            )
        });
        let tree = gix::objs::Tree { entries };
        let mut raw = Vec::new();
        tree.write_to(&mut raw).unwrap();
        ObjWrite::write_buf(repo, gix::objs::Kind::Tree, &raw).unwrap()
    }

    #[test]
    fn sparse_checkout_trees_skips_untouched_subtrees_without_sparse_policy() {
        use crate::discovery::{OpenHooks, open_fail_closed};
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let repo = gix::init(&repo_dir).unwrap();

        let blob_v1 = repo.write_blob(b"v1\n").unwrap().detach();
        let blob_v2 = repo.write_blob(b"v2\n").unwrap().detach();
        let blob_untouched = repo.write_blob(b"untouched\n").unwrap().detach();
        // Deliberately non-existent subtree OID shared identically by base and target trees.
        // Calling `index_from_tree` would fail trying to read this missing tree object.
        let missing_subtree_oid = gix::ObjectId::Sha1([0xab; 20]);

        let base_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "changed.txt".into(),
                    oid: blob_v1,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "untouched".into(),
                    oid: missing_subtree_oid,
                },
            ],
        );
        let target_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "changed.txt".into(),
                    oid: blob_v2,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "untouched".into(),
                    oid: missing_subtree_oid,
                },
            ],
        );

        fs::write(repo_dir.join("changed.txt"), b"v1\n").unwrap();
        let mut idx_state = gix::index::State::new(repo.object_hash());
        idx_state.dangerously_push_entry(
            Stat::default(),
            blob_v1,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"changed.txt"),
        );
        let untouched_stat = Stat {
            size: 10,
            ..Stat::default()
        };
        idx_state.dangerously_push_entry(
            untouched_stat,
            blob_untouched,
            Flags::ASSUME_VALID,
            Mode::FILE,
            BStr::new(b"untouched/deep.txt"),
        );
        idx_state.sort_entries();
        let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
        idx_file
            .write(Default::default(), Default::default())
            .unwrap();

        let env = test_env(tmp.path());
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        sparse_checkout_trees(&opened, base_tree, target_tree).unwrap();

        assert_eq!(
            fs::read_to_string(repo_dir.join("changed.txt")).unwrap(),
            "v2\n"
        );
        let updated_idx = opened.repo.open_index().unwrap();
        assert_eq!(updated_idx.entries().len(), 2);
        let changed = updated_idx
            .entry_by_path(BStr::new(b"changed.txt"))
            .unwrap();
        assert_eq!(changed.id, blob_v2);
        let untouched = updated_idx
            .entry_by_path(BStr::new(b"untouched/deep.txt"))
            .unwrap();
        assert_eq!(untouched.id, blob_untouched);
        assert_eq!(untouched.stat.size, 10);
        assert!(untouched.flags.contains(Flags::ASSUME_VALID));
    }

    #[test]
    fn sparse_checkout_trees_skips_untouched_subtrees_with_sparse_policy_enabled() {
        use crate::discovery::{OpenHooks, open_fail_closed};
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let repo = gix::init(&repo_dir).unwrap();

        let blob_v1 = repo.write_blob(b"v1\n").unwrap().detach();
        let blob_v2 = repo.write_blob(b"v2\n").unwrap().detach();
        let blob_untouched = repo.write_blob(b"omitted\n").unwrap().detach();
        let missing_subtree_oid = gix::ObjectId::Sha1([0xcd; 20]);

        let selected_v1 = write_raw_tree(
            &repo,
            vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "a.txt".into(),
                oid: blob_v1,
            }],
        );
        let selected_v2 = write_raw_tree(
            &repo,
            vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "a.txt".into(),
                oid: blob_v2,
            }],
        );
        let base_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "selected".into(),
                    oid: selected_v1,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "untouched".into(),
                    oid: missing_subtree_oid,
                },
            ],
        );
        let target_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "selected".into(),
                    oid: selected_v2,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "untouched".into(),
                    oid: missing_subtree_oid,
                },
            ],
        );

        let git_dir = repo.git_dir();
        let mut config = fs::read_to_string(git_dir.join("config")).unwrap();
        config.push_str("\n[core]\n\tsparseCheckout = true\n\tsparseCheckoutCone = true\n");
        fs::write(git_dir.join("config"), config).unwrap();
        fs::create_dir_all(git_dir.join("info")).unwrap();
        fs::write(
            git_dir.join("info/sparse-checkout"),
            b"/*\n!/*/\n/selected/\n",
        )
        .unwrap();

        fs::create_dir_all(repo_dir.join("selected")).unwrap();
        fs::write(repo_dir.join("selected/a.txt"), b"v1\n").unwrap();

        let mut idx_state = gix::index::State::new(repo.object_hash());
        idx_state.dangerously_push_entry(
            Stat::default(),
            blob_v1,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"selected/a.txt"),
        );
        idx_state.dangerously_push_entry(
            Stat::default(),
            blob_untouched,
            Flags::SKIP_WORKTREE | Flags::EXTENDED,
            Mode::FILE,
            BStr::new(b"untouched/deep.txt"),
        );
        idx_state.sort_entries();
        let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
        idx_file
            .write(Default::default(), Default::default())
            .unwrap();

        let env = test_env(tmp.path());
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        sparse_checkout_trees(&opened, base_tree, target_tree).unwrap();

        assert_eq!(
            fs::read_to_string(repo_dir.join("selected/a.txt")).unwrap(),
            "v2\n"
        );
        assert!(!repo_dir.join("untouched").exists());
        let updated_idx = opened.repo.open_index().unwrap();
        let sel = updated_idx
            .entry_by_path(BStr::new(b"selected/a.txt"))
            .unwrap();
        assert_eq!(sel.id, blob_v2);
        assert!(!sel.flags.contains(Flags::SKIP_WORKTREE));
        let omitted = updated_idx
            .entry_by_path(BStr::new(b"untouched/deep.txt"))
            .unwrap();
        assert_eq!(omitted.id, blob_untouched);
        assert!(omitted.flags.contains(Flags::SKIP_WORKTREE));
    }

    #[test]
    fn check_staged_vs_baseline_matches_tree_order_for_tricky_filenames() {
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo = gix::init(tmp.path().join("repo")).unwrap();
        let blob1 = repo.write_blob(b"1\n").unwrap().detach();
        let blob2 = repo.write_blob(b"2\n").unwrap().detach();

        let ad_tree = write_raw_tree(
            &repo,
            vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "y".into(),
                oid: blob1,
            }],
        );
        let a_tree = write_raw_tree(
            &repo,
            vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "x".into(),
                oid: blob1,
            }],
        );
        // Exercises Git tree name_order boundary around '/' (ASCII 47):
        // '-' (45) < '.' (46) < '/' (47) < '0' (48) < '_' (95).
        let base_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "a-b".into(),
                    oid: blob1,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "a.c".into(),
                    oid: blob1,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "a.d".into(),
                    oid: ad_tree,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "a".into(),
                    oid: a_tree,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "a0".into(),
                    oid: blob1,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "a_".into(),
                    oid: blob1,
                },
            ],
        );

        let build_index = |entries: &[(&[u8], gix::ObjectId)]| {
            let mut state = gix::index::State::new(repo.object_hash());
            for &(path, id) in entries {
                state.dangerously_push_entry(
                    Stat::default(),
                    id,
                    Flags::empty(),
                    Mode::FILE,
                    BStr::new(path),
                );
            }
            state.sort_entries();
            state
        };

        let base_entries: &[(&[u8], gix::ObjectId)] = &[
            (b"a-b", blob1),
            (b"a.c", blob1),
            (b"a.d/y", blob1),
            (b"a/x", blob1),
            (b"a0", blob1),
            (b"a_", blob1),
        ];

        // 1. Exact match passes.
        let protect = test_protect_options();
        let clean_idx = build_index(base_entries);
        check_staged_vs_baseline(&repo, base_tree, &clean_idx, None, protect).unwrap();

        // 2. Staged modification fails with None diff, passes when matching tree_diff.after.
        let mod_idx = build_index(&[
            (b"a-b", blob1),
            (b"a.c", blob1),
            (b"a.d/y", blob1),
            (b"a/x", blob2),
            (b"a0", blob1),
            (b"a_", blob1),
        ]);
        assert_eq!(
            check_staged_vs_baseline(&repo, base_tree, &mod_idx, None, protect),
            Err(SparseMergeError::StagedConflict("a/x".to_string()))
        );
        let mut diff = BTreeMap::new();
        diff.insert(
            BString::from("a/x"),
            TreeDiffEntry {
                before: Some(TreeEntry {
                    id: blob1,
                    mode: Mode::FILE,
                }),
                after: Some(TreeEntry {
                    id: blob2,
                    mode: Mode::FILE,
                }),
            },
        );
        check_staged_vs_baseline(&repo, base_tree, &mod_idx, Some(&diff), protect).unwrap();

        // 3. Staged deletion fails unless tree_diff deletes that path.
        let del_idx = build_index(&[
            (b"a-b", blob1),
            (b"a.c", blob1),
            (b"a/x", blob1),
            (b"a0", blob1),
            (b"a_", blob1),
        ]);
        assert_eq!(
            check_staged_vs_baseline(&repo, base_tree, &del_idx, Some(&diff), protect),
            Err(SparseMergeError::StagedConflict("a.d/y".to_string()))
        );
        diff.insert(
            BString::from("a.d/y"),
            TreeDiffEntry {
                before: Some(TreeEntry {
                    id: blob1,
                    mode: Mode::FILE,
                }),
                after: None,
            },
        );
        check_staged_vs_baseline(&repo, base_tree, &del_idx, Some(&diff), protect).unwrap();

        // 4. Staged addition at tail fails unless tree_diff adds the exact same entry.
        let add_idx = build_index(&[
            (b"a-b", blob1),
            (b"a.c", blob1),
            (b"a.d/y", blob1),
            (b"a/x", blob1),
            (b"a0", blob1),
            (b"a_", blob1),
            (b"zzz", blob2),
        ]);
        assert_eq!(
            check_staged_vs_baseline(&repo, base_tree, &add_idx, Some(&diff), protect),
            Err(SparseMergeError::StagedConflict("zzz".to_string()))
        );
        diff.insert(
            BString::from("zzz"),
            TreeDiffEntry {
                before: None,
                after: Some(TreeEntry {
                    id: blob2,
                    mode: Mode::FILE,
                }),
            },
        );
        check_staged_vs_baseline(&repo, base_tree, &add_idx, Some(&diff), protect).unwrap();
    }

    #[test]
    fn tree_lookup_cache_reads_only_ancestor_gitattributes_for_selected_paths() {
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo = gix::init(tmp.path().join("repo")).unwrap();
        let root_attr = repo.write_blob(b"*.txt text\n").unwrap().detach();
        let sub_attr = repo.write_blob(b"*.txt eol=lf\n").unwrap().detach();
        let file_blob = repo.write_blob(b"hello\n").unwrap().detach();
        let missing_subtree_oid = gix::ObjectId::Sha1([0xef; 20]);

        let sub_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: ".gitattributes".into(),
                    oid: sub_attr,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "file.txt".into(),
                    oid: file_blob,
                },
            ],
        );
        let root_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: ".gitattributes".into(),
                    oid: root_attr,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "sub".into(),
                    oid: sub_tree,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "untouched".into(),
                    oid: missing_subtree_oid,
                },
            ],
        );

        let mut cache = TreeLookupCache::new(
            &repo,
            root_tree,
            gix::validate::path::component::Options {
                protect_windows: false,
                protect_hfs: true,
                protect_ntfs: true,
            },
        );
        let attr_idx = cache
            .build_attr_index([BStr::new(b"sub/file.txt")], false)
            .unwrap();
        let found: Vec<(BString, gix::ObjectId)> = attr_idx
            .entries()
            .iter()
            .map(|e| (e.path(&attr_idx).to_owned(), e.id))
            .collect();
        assert_eq!(
            found,
            vec![
                (BString::from(".gitattributes"), root_attr),
                (BString::from("sub/.gitattributes"), sub_attr),
            ]
        );
    }

    fn write_raw_tree_bytes(
        repo: &gix::Repository,
        entries: &[(&[u8], &[u8], gix::ObjectId)],
    ) -> gix::ObjectId {
        let mut raw = Vec::new();
        for &(mode, name, oid) in entries {
            raw.extend_from_slice(mode);
            raw.push(b' ');
            raw.extend_from_slice(name);
            raw.push(0);
            raw.extend_from_slice(oid.as_bytes());
        }
        ObjWrite::write_buf(repo, gix::objs::Kind::Tree, &raw).unwrap()
    }

    fn test_protect_options() -> gix::validate::path::component::Options {
        gix::validate::path::component::Options {
            protect_windows: false,
            protect_hfs: true,
            protect_ntfs: true,
        }
    }

    #[test]
    fn diff_tree_entries_rejects_malformed_raw_names_and_empty_protected_dirs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = gix::init(tmp.path().join("repo")).unwrap();
        repo.objects.enable_object_memory();

        let protect = test_protect_options();
        let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());
        let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"payload\n").unwrap();
        let base = write_raw_tree_bytes(&repo, &[(b"100644", b"ok.txt", blob)]);
        let nested_ok = write_raw_tree_bytes(&repo, &[(b"100644", b"c.txt", blob)]);

        // 1. Raw blob or tree name containing '/' (would look valid if flattened first).
        let slash_blob = write_raw_tree_bytes(&repo, &[(b"100644", b"foo/bar", blob)]);
        assert!(
            diff_tree_entries(&repo, base, slash_blob, protect).is_err(),
            "blob entry with '/' in raw filename must fail closed"
        );
        let slash_tree = write_raw_tree_bytes(&repo, &[(b"40000", b"foo/bar", nested_ok)]);
        assert!(
            diff_tree_entries(&repo, base, slash_tree, protect).is_err(),
            "tree entry with '/' in raw filename must fail closed"
        );

        // 2. Empty raw entry name on blob or tree (would be dropped by path flattening).
        let empty_name_blob = write_raw_tree_bytes(&repo, &[(b"100644", b"", blob)]);
        assert!(
            diff_tree_entries(&repo, base, empty_name_blob, protect).is_err(),
            "empty raw blob name must fail closed"
        );
        let empty_name_tree = write_raw_tree_bytes(&repo, &[(b"40000", b"", nested_ok)]);
        assert!(
            diff_tree_entries(&repo, base, empty_name_tree, protect).is_err(),
            "empty raw tree name must fail closed"
        );

        // 3. Relative names '.' and '..' on blobs and empty directories.
        for bad_name in [b"." as &[u8], b".."] {
            let rel_blob = write_raw_tree_bytes(&repo, &[(b"100644", bad_name, blob)]);
            assert!(diff_tree_entries(&repo, base, rel_blob, protect).is_err());
            let rel_dir = write_raw_tree_bytes(&repo, &[(b"40000", bad_name, empty_tree)]);
            assert!(diff_tree_entries(&repo, base, rel_dir, protect).is_err());
        }

        // 4. Tree-only changes: empty protected directories at root and nested,
        //    covering ASCII, NTFS shortname, HFS-ignorable codepoint, and deletions.
        for protected_dir in [
            b".git" as &[u8],
            b".GIT",
            b"GIT~1",
            ".g\u{200c}it".as_bytes(),
        ] {
            let root_empty = write_raw_tree_bytes(
                &repo,
                &[
                    (b"40000", protected_dir, empty_tree),
                    (b"100644", b"ok.txt", blob),
                ],
            );
            assert!(
                diff_tree_entries(&repo, base, root_empty, protect).is_err(),
                "adding empty protected dir {:?} must fail closed",
                BStr::new(protected_dir)
            );
            assert!(
                diff_tree_entries(&repo, root_empty, base, protect).is_err(),
                "deleting empty protected dir {:?} must fail closed",
                BStr::new(protected_dir)
            );

            let sub_with_empty =
                write_raw_tree_bytes(&repo, &[(b"40000", protected_dir, empty_tree)]);
            let nested_empty = write_raw_tree_bytes(
                &repo,
                &[
                    (b"100644", b"ok.txt", blob),
                    (b"40000", b"sub", sub_with_empty),
                ],
            );
            assert!(
                diff_tree_entries(&repo, base, nested_empty, protect).is_err(),
                "nested empty protected dir {:?} must fail closed",
                BStr::new(protected_dir)
            );
        }

        // 5. Symlinked `.gitmodules` fails on addition, deletion, and mode transitions.
        let sym_gm = write_raw_tree_bytes(&repo, &[(b"120000", b".gitmodules", blob)]);
        let reg_gm = write_raw_tree_bytes(&repo, &[(b"100644", b".gitmodules", blob)]);
        assert!(diff_tree_entries(&repo, base, sym_gm, protect).is_err());
        assert!(diff_tree_entries(&repo, sym_gm, base, protect).is_err());
        assert!(diff_tree_entries(&repo, reg_gm, sym_gm, protect).is_err());
        assert!(diff_tree_entries(&repo, sym_gm, reg_gm, protect).is_err());

        // 6. A valid empty directory passes raw validation cleanly.
        let valid_empty = write_raw_tree_bytes(
            &repo,
            &[
                (b"40000", b"empty", empty_tree),
                (b"100644", b"ok.txt", blob),
            ],
        );
        let diff = diff_tree_entries(&repo, base, valid_empty, protect).unwrap();
        assert!(diff.is_empty());
    }

    #[test]
    fn diff_tree_entries_rejects_noncanonical_raw_modes_and_malformed_tree_structure() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = gix::init(tmp.path().join("repo")).unwrap();
        repo.objects.enable_object_memory();

        let protect = test_protect_options();
        let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());
        let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"payload\n").unwrap();
        let canonical_file = write_raw_tree_bytes(&repo, &[(b"100644", b"f.txt", blob)]);
        let canonical_dir = write_raw_tree_bytes(&repo, &[(b"40000", b"d", empty_tree)]);

        // 1. Noncanonical blob, invalid file-type, symlink, and commit modes.
        for bad_mode in [
            b"100664" as &[u8],
            b"100600",
            b"100777",
            b"140000",
            b"010000",
            b"000000",
            b"120755",
            b"160755",
        ] {
            let malformed = write_raw_tree_bytes(&repo, &[(bad_mode, b"f.txt", blob)]);
            assert!(
                diff_tree_entries(&repo, empty_tree, malformed, protect).is_err(),
                "adding mode {:?} must fail closed",
                BStr::new(bad_mode)
            );
            assert!(
                diff_tree_entries(&repo, canonical_file, malformed, protect).is_err(),
                "changing mode 100644 -> {:?} on same OID must fail closed",
                BStr::new(bad_mode)
            );
        }

        // 2. Zero-padded and permission-bearing tree modes (even on identical subtree OID).
        for bad_tree_mode in [b"040000" as &[u8], b"040755"] {
            let malformed_dir = write_raw_tree_bytes(&repo, &[(bad_tree_mode, b"d", empty_tree)]);
            assert!(
                diff_tree_entries(&repo, empty_tree, malformed_dir, protect).is_err(),
                "adding tree mode {:?} must fail closed",
                BStr::new(bad_tree_mode)
            );
            assert!(
                diff_tree_entries(&repo, canonical_dir, malformed_dir, protect).is_err(),
                "changing tree mode 40000 -> {:?} on same OID must fail closed",
                BStr::new(bad_tree_mode)
            );
        }

        // 3. Unsorted tree entries fail closed.
        let unsorted = write_raw_tree_bytes(
            &repo,
            &[(b"100644", b"b.txt", blob), (b"100644", b"a.txt", blob)],
        );
        assert!(diff_tree_entries(&repo, empty_tree, unsorted, protect).is_err());

        // 4. Same-tree file/directory collision fails closed even with an
        //    intervening entry in canonical `name_order` (`"a" < "a-b" < "a/"`).
        let sub = write_raw_tree_bytes(&repo, &[(b"100644", b"x.txt", blob)]);
        let collision = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a", blob),
                (b"100644", b"a-b", blob),
                (b"40000", b"a", sub),
            ],
        );
        assert!(diff_tree_entries(&repo, empty_tree, collision, protect).is_err());
    }

    #[test]
    fn tree_lookup_cache_and_staged_baseline_validate_raw_tree_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = gix::init(tmp.path().join("repo")).unwrap();
        repo.objects.enable_object_memory();

        let protect = test_protect_options();
        let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"hello\n").unwrap();
        let leaf_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"file.txt", blob)]);

        // 1. TreeLookupCache rejects noncanonical ancestor tree mode, protected
        //    ancestor directory, noncanonical leaf mode, and noncanonical .gitattributes.
        let bad_dir_mode = write_raw_tree_bytes(&repo, &[(b"040755", b"sub", leaf_tree)]);
        assert!(
            TreeLookupCache::new(&repo, bad_dir_mode, protect)
                .lookup_leaf(BStr::new(b"sub/file.txt"))
                .is_err()
        );
        let dotgit_dir = write_raw_tree_bytes(&repo, &[(b"40000", b".git", leaf_tree)]);
        assert!(
            TreeLookupCache::new(&repo, dotgit_dir, protect)
                .lookup_leaf(BStr::new(b".git/file.txt"))
                .is_err()
        );
        let bad_leaf_mode = write_raw_tree_bytes(&repo, &[(b"100664", b"file.txt", blob)]);
        assert!(
            TreeLookupCache::new(&repo, bad_leaf_mode, protect)
                .lookup_leaf(BStr::new(b"file.txt"))
                .is_err()
        );
        let bad_attr_mode = write_raw_tree_bytes(
            &repo,
            &[
                (b"100664", b".gitattributes", blob),
                (b"100644", b"file.txt", blob),
            ],
        );
        assert!(
            TreeLookupCache::new(&repo, bad_attr_mode, protect)
                .build_attr_index([BStr::new(b"file.txt")], false)
                .is_err()
        );
        let unsorted_target = write_raw_tree_bytes(
            &repo,
            &[(b"100644", b"z.txt", blob), (b"100644", b"a.txt", blob)],
        );
        assert!(
            TreeLookupCache::new(&repo, unsorted_target, protect)
                .lookup_leaf(BStr::new(b"a.txt"))
                .is_err()
        );
        let dup_target = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a", blob),
                (b"100644", b"a-b", blob),
                (b"40000", b"a", leaf_tree),
            ],
        );
        assert!(
            TreeLookupCache::new(&repo, dup_target, protect)
                .lookup_leaf(BStr::new(b"a"))
                .is_err()
        );

        // 2. check_staged_vs_baseline rejects malformed baseline trees.
        let empty_idx = gix::index::State::new(repo.object_hash());
        let slash_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"a/b", blob)]);
        assert!(matches!(
            check_staged_vs_baseline(&repo, slash_tree, &empty_idx, None, protect),
            Err(SparseMergeError::Other(_))
        ));
        let bad_mode_tree = write_raw_tree_bytes(&repo, &[(b"140000", b"sock", blob)]);
        assert!(matches!(
            check_staged_vs_baseline(&repo, bad_mode_tree, &empty_idx, None, protect),
            Err(SparseMergeError::Other(_))
        ));
        let dotgit_tree = write_raw_tree_bytes(&repo, &[(b"40000", b".git", leaf_tree)]);
        assert!(matches!(
            check_staged_vs_baseline(&repo, dotgit_tree, &empty_idx, None, protect),
            Err(SparseMergeError::Other(_))
        ));
        let unsorted_tree = write_raw_tree_bytes(
            &repo,
            &[(b"100644", b"z.txt", blob), (b"100644", b"a.txt", blob)],
        );
        assert!(matches!(
            check_staged_vs_baseline(&repo, unsorted_tree, &empty_idx, None, protect),
            Err(SparseMergeError::Other(_))
        ));
    }

    #[test]
    fn sparse_merge_refuses_malformed_tree_before_publishing_objects_or_merge_head() {
        use crate::discovery::{OpenHooks, open_fail_closed};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let repo = gix::init(&repo_dir).unwrap();

        let blob_v1 = repo.write_blob(b"v1\n").unwrap().detach();
        let blob_evil = repo.write_blob(b"evil\n").unwrap().detach();
        let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());

        let base_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"a.txt", blob_v1)]);
        let sig = gix::actor::Signature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            time: gix::date::Time::new(1_700_000_000, 0),
        };
        let head_commit = repo
            .commit_as(
                sig.to_ref(&mut Default::default()),
                sig.to_ref(&mut Default::default()),
                "HEAD",
                "base\n",
                base_tree,
                gix::commit::NO_PARENT_IDS,
            )
            .unwrap()
            .detach();

        fs::write(repo_dir.join("a.txt"), b"v1\n").unwrap();
        let mut idx_state = gix::index::State::new(repo.object_hash());
        idx_state.dangerously_push_entry(
            Stat::default(),
            blob_v1,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"a.txt"),
        );
        idx_state.sort_entries();
        let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
        idx_file
            .write(Default::default(), Default::default())
            .unwrap();

        let env = test_env(tmp.path());
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        let malformed_trees = [
            // Empty `.git` directory (tree-only change).
            write_raw_tree_bytes(
                &opened.repo,
                &[
                    (b"40000", b".git", empty_tree),
                    (b"100644", b"a.txt", blob_v1),
                ],
            ),
            // Raw blob name containing '/'.
            write_raw_tree_bytes(
                &opened.repo,
                &[
                    (b"100644", b"a.txt", blob_v1),
                    (b"100644", b"foo/bar", blob_evil),
                ],
            ),
            // Noncanonical raw blob mode.
            write_raw_tree_bytes(
                &opened.repo,
                &[
                    (b"100644", b"a.txt", blob_v1),
                    (b"100664", b"b.txt", blob_evil),
                ],
            ),
        ];

        for bad_tree in malformed_trees {
            assert!(sparse_checkout_trees(&opened, base_tree, bad_tree).is_err());

            let bad_commit = opened
                .repo
                .write_object(&gix::objs::Commit {
                    tree: bad_tree,
                    parents: [head_commit].into(),
                    author: sig.clone(),
                    committer: sig.clone(),
                    encoding: None,
                    message: "bad\n".into(),
                    extra_headers: Vec::new(),
                })
                .unwrap()
                .detach();
            assert!(merge_clean_into_index(&opened, bad_commit).is_err());
            assert!(
                !opened.git_dir.join("MERGE_HEAD").exists(),
                "MERGE_HEAD must not be written when preflight rejects a malformed tree"
            );
            assert!(!repo_dir.join("foo").exists());
            assert!(!repo_dir.join("b.txt").exists());
            let idx = opened.repo.open_index().unwrap();
            assert_eq!(idx.entries().len(), 1);
            assert_eq!(idx.entries()[0].path(&idx), BStr::new(b"a.txt"));
        }

        // Also verify a 3-way merge that synthesizes a new merged blob in RAM
        // refuses to persist that blob or MERGE_HEAD when the merged tree
        // introduces a protected `.git` subtree.
        let base_lines = repo.write_blob(b"1\n2\n3\n4\n5\n6\n7\n").unwrap().detach();
        let our_lines = repo
            .write_blob(b"ours\n1\n2\n3\n4\n5\n6\n7\n")
            .unwrap()
            .detach();
        let their_lines = repo
            .write_blob(b"1\n2\n3\n4\n5\n6\n7\ntheirs\n")
            .unwrap()
            .detach();
        let expected_merged_blob = gix::objs::compute_hash(
            opened.repo.object_hash(),
            gix::objs::Kind::Blob,
            b"ours\n1\n2\n3\n4\n5\n6\n7\ntheirs\n",
        )
        .unwrap();
        let base_3way_tree =
            write_raw_tree_bytes(&opened.repo, &[(b"100644", b"a.txt", base_lines)]);
        let base_3way_commit = opened
            .repo
            .commit_as(
                sig.to_ref(&mut Default::default()),
                sig.to_ref(&mut Default::default()),
                "HEAD",
                "3way base\n",
                base_3way_tree,
                [head_commit],
            )
            .unwrap()
            .detach();
        let our_3way_tree = write_raw_tree_bytes(&opened.repo, &[(b"100644", b"a.txt", our_lines)]);
        opened
            .repo
            .commit_as(
                sig.to_ref(&mut Default::default()),
                sig.to_ref(&mut Default::default()),
                "HEAD",
                "ours\n",
                our_3way_tree,
                [base_3way_commit],
            )
            .unwrap();
        fs::write(repo_dir.join("a.txt"), b"ours\n1\n2\n3\n4\n5\n6\n7\n").unwrap();
        let mut idx_3way = gix::index::State::new(opened.repo.object_hash());
        idx_3way.dangerously_push_entry(
            Stat::default(),
            our_lines,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"a.txt"),
        );
        idx_3way.sort_entries();
        let mut idx_file_3way = gix::index::File::from_state(idx_3way, opened.repo.index_path());
        idx_file_3way
            .write(Default::default(), Default::default())
            .unwrap();

        let inner_dotgit = write_raw_tree_bytes(&opened.repo, &[(b"100644", b"config", blob_evil)]);
        let sub_with_dotgit =
            write_raw_tree_bytes(&opened.repo, &[(b"40000", b".git", inner_dotgit)]);
        let their_3way_tree = write_raw_tree_bytes(
            &opened.repo,
            &[
                (b"100644", b"a.txt", their_lines),
                (b"40000", b"sub", sub_with_dotgit),
            ],
        );
        let their_3way_commit = opened
            .repo
            .write_object(&gix::objs::Commit {
                tree: their_3way_tree,
                parents: [base_3way_commit].into(),
                author: sig.clone(),
                committer: sig.clone(),
                encoding: None,
                message: "theirs\n".into(),
                extra_headers: Vec::new(),
            })
            .unwrap()
            .detach();
        let opened_3way = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        assert!(merge_clean_into_index(&opened_3way, their_3way_commit).is_err());
        assert!(
            opened_3way
                .repo
                .try_find_object(expected_merged_blob)
                .unwrap()
                .is_none(),
            "newly merged blob must stay quarantined in memory when malformed tree preflight fails"
        );
        assert!(!opened_3way.git_dir.join("MERGE_HEAD").exists());
    }

    #[test]
    fn deep_in_memory_tree_traversals_do_not_overflow_stack() {
        const DEPTH: usize = 3_000;

        let handle = std::thread::Builder::new()
            .name("deep-tree-traversal".to_string())
            .stack_size(1024 * 1024)
            .spawn(|| {
                let tmp = tempfile::TempDir::new().unwrap();
                let mut repo = gix::init(tmp.path().join("repo")).unwrap();
                repo.objects.enable_object_memory();

                let protect = test_protect_options();
                let root_attr =
                    ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt text\n").unwrap();
                let deep_attr =
                    ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt eol=lf\n").unwrap();
                let blob_v1 = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"v1\n").unwrap();
                let blob_v2 = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"v2\n").unwrap();

                let mut before_id = write_raw_tree_bytes(
                    &repo,
                    &[
                        (b"100644", b".gitattributes", deep_attr),
                        (b"100644", b"leaf.txt", blob_v1),
                    ],
                );
                let mut after_id = write_raw_tree_bytes(
                    &repo,
                    &[
                        (b"100644", b".gitattributes", deep_attr),
                        (b"100644", b"leaf.txt", blob_v2),
                    ],
                );
                for level in (0..DEPTH).rev() {
                    if level == 0 {
                        before_id = write_raw_tree_bytes(
                            &repo,
                            &[
                                (b"100644", b".gitattributes", root_attr),
                                (b"40000", b"d", before_id),
                            ],
                        );
                        after_id = write_raw_tree_bytes(
                            &repo,
                            &[
                                (b"100644", b".gitattributes", root_attr),
                                (b"40000", b"d", after_id),
                            ],
                        );
                    } else {
                        before_id = write_raw_tree_bytes(&repo, &[(b"40000", b"d", before_id)]);
                        after_id = write_raw_tree_bytes(&repo, &[(b"40000", b"d", after_id)]);
                    }
                }

                let mut deep_dir = BString::new(Vec::with_capacity(DEPTH * 2));
                for i in 0..DEPTH {
                    if i > 0 {
                        deep_dir.push(b'/');
                    }
                    deep_dir.push(b'd');
                }
                let deep_leaf = join_entry_path(deep_dir.as_bstr(), BStr::new(b"leaf.txt"));
                let deep_attr_path =
                    join_entry_path(deep_dir.as_bstr(), BStr::new(b".gitattributes"));

                // 1. Explicit-state tree diff.
                let diff = diff_tree_entries(&repo, before_id, after_id, protect).unwrap();
                assert_eq!(diff.len(), 1);
                let leaf_diff = diff.get(&deep_leaf).unwrap();
                assert_eq!(
                    leaf_diff.before,
                    Some(TreeEntry {
                        id: blob_v1,
                        mode: Mode::FILE,
                    })
                );
                assert_eq!(
                    leaf_diff.after,
                    Some(TreeEntry {
                        id: blob_v2,
                        mode: Mode::FILE,
                    })
                );

                // 2. Explicit-state staged-baseline comparison.
                let mut clean_idx = gix::index::State::new(repo.object_hash());
                clean_idx.dangerously_push_entry(
                    Stat::default(),
                    root_attr,
                    Flags::empty(),
                    Mode::FILE,
                    BStr::new(b".gitattributes"),
                );
                clean_idx.dangerously_push_entry(
                    Stat::default(),
                    deep_attr,
                    Flags::empty(),
                    Mode::FILE,
                    deep_attr_path.as_bstr(),
                );
                clean_idx.dangerously_push_entry(
                    Stat::default(),
                    blob_v1,
                    Flags::empty(),
                    Mode::FILE,
                    deep_leaf.as_bstr(),
                );
                clean_idx.sort_entries();
                check_staged_vs_baseline(&repo, before_id, &clean_idx, Some(&diff), protect)
                    .unwrap();

                let mut dirty_idx = gix::index::State::new(repo.object_hash());
                dirty_idx.dangerously_push_entry(
                    Stat::default(),
                    root_attr,
                    Flags::empty(),
                    Mode::FILE,
                    BStr::new(b".gitattributes"),
                );
                dirty_idx.dangerously_push_entry(
                    Stat::default(),
                    deep_attr,
                    Flags::empty(),
                    Mode::FILE,
                    deep_attr_path.as_bstr(),
                );
                dirty_idx.dangerously_push_entry(
                    Stat::default(),
                    blob_v2,
                    Flags::empty(),
                    Mode::FILE,
                    deep_leaf.as_bstr(),
                );
                dirty_idx.sort_entries();
                assert_eq!(
                    check_staged_vs_baseline(&repo, before_id, &dirty_idx, None, protect),
                    Err(SparseMergeError::StagedConflict(
                        deep_leaf.to_str_lossy().into_owned()
                    ))
                );

                // 3. Iterative target-ancestor lookup and `.gitattributes` index build.
                let mut cache = TreeLookupCache::new(&repo, after_id, protect);
                assert_eq!(
                    cache.lookup_leaf(deep_leaf.as_bstr()).unwrap(),
                    Some(TreeEntry {
                        id: blob_v2,
                        mode: Mode::FILE,
                    })
                );
                let attr_idx = cache
                    .build_attr_index([deep_leaf.as_bstr()], false)
                    .unwrap();
                let attrs: Vec<(BString, gix::ObjectId)> = attr_idx
                    .entries()
                    .iter()
                    .map(|e| (e.path(&attr_idx).to_owned(), e.id))
                    .collect();
                assert_eq!(
                    attrs,
                    vec![
                        (BString::from(".gitattributes"), root_attr),
                        (deep_attr_path, deep_attr),
                    ]
                );
            })
            .unwrap();

        handle.join().unwrap();
    }

    struct WideSparseFixture {
        _tmp: tempfile::TempDir,
        repo_dir: std::path::PathBuf,
        env: crate::discovery::DiscoveryEnv,
        tree_id: gix::ObjectId,
        file_blob: gix::ObjectId,
        untouched_blob: gix::ObjectId,
        wide_entry_count: usize,
    }

    fn build_wide_sparse_fixture(file_count: usize, initially_omitted: bool) -> WideSparseFixture {
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let repo = gix::init(&repo_dir).unwrap();

        let file_blob = repo.write_blob(b"line1\nline2\n").unwrap().detach();
        let attrs_blob = repo.write_blob(b"*.txt text eol=crlf\n").unwrap().detach();
        let untouched_blob = repo.write_blob(b"untouched\n").unwrap().detach();
        // Deliberately missing subtree OID: reading it would fail.
        let missing_subtree_oid = gix::ObjectId::Sha1([0xde; 20]);

        let mut wide_entries = Vec::with_capacity(file_count + 1);
        wide_entries.push(TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: ".gitattributes".into(),
            oid: attrs_blob,
        });
        for i in 0..file_count {
            wide_entries.push(TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: format!("file_{i:04}.txt").into(),
                oid: file_blob,
            });
        }
        let wide_entry_count = wide_entries.len();
        let wide_tree = write_raw_tree(&repo, wide_entries);
        let tree_id = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "untouched".into(),
                    oid: missing_subtree_oid,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "wide".into(),
                    oid: wide_tree,
                },
            ],
        );

        let git_dir = repo.git_dir();
        let mut config = fs::read_to_string(git_dir.join("config")).unwrap();
        config.push_str("\n[core]\n\tsparseCheckout = true\n\tsparseCheckoutCone = true\n");
        fs::write(git_dir.join("config"), config).unwrap();
        fs::create_dir_all(git_dir.join("info")).unwrap();

        let mut idx_state = gix::index::State::new(repo.object_hash());
        idx_state.dangerously_push_entry(
            Stat::default(),
            untouched_blob,
            Flags::SKIP_WORKTREE | Flags::EXTENDED,
            Mode::FILE,
            BStr::new(b"untouched/deep.txt"),
        );

        let wide_flags = if initially_omitted {
            Flags::SKIP_WORKTREE | Flags::EXTENDED
        } else {
            Flags::empty()
        };
        if !initially_omitted {
            fs::create_dir_all(repo_dir.join("wide")).unwrap();
            fs::write(
                repo_dir.join("wide/.gitattributes"),
                b"*.txt text eol=crlf\n",
            )
            .unwrap();
        }
        idx_state.dangerously_push_entry(
            Stat::default(),
            attrs_blob,
            wide_flags,
            Mode::FILE,
            BStr::new(b"wide/.gitattributes"),
        );
        for i in 0..file_count {
            let rel = format!("wide/file_{i:04}.txt");
            if !initially_omitted {
                fs::write(repo_dir.join(&rel), b"line1\r\nline2\r\n").unwrap();
            }
            idx_state.dangerously_push_entry(
                Stat::default(),
                file_blob,
                wide_flags,
                Mode::FILE,
                BStr::new(rel.as_bytes()),
            );
        }
        idx_state.sort_entries();
        let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
        idx_file
            .write(Default::default(), Default::default())
            .unwrap();

        let env = test_env(tmp.path());
        WideSparseFixture {
            _tmp: tmp,
            repo_dir,
            env,
            tree_id,
            file_blob,
            untouched_blob,
            wide_entry_count,
        }
    }

    #[test]
    fn plan_sparse_transition_wide_expansion_scales_subquadratically() {
        use crate::discovery::{OpenHooks, open_fail_closed};

        let run_expansion = |file_count: usize| -> TreeLookupStats {
            let fx = build_wide_sparse_fixture(file_count, true);
            fs::write(
                fx.repo_dir.join(".git/info/sparse-checkout"),
                b"/*\n!/*/\n/wide/\n",
            )
            .unwrap();
            let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
            let current_index = opened.repo.open_index().unwrap();
            let plan = plan_sparse_transition(
                &opened,
                &opened.repo,
                &fx.repo_dir,
                fx.tree_id,
                fx.tree_id,
                &current_index,
                false,
            )
            .unwrap();
            let stats = plan.lookup_stats;

            // Only root (2 entries) and `wide` (file_count + 1 entries) are read and decoded once.
            assert_eq!(stats.tree_reads, 2);
            assert_eq!(stats.decoded_entries, 2 + fx.wide_entry_count);

            apply_sparse_plan(&opened, &fx.repo_dir, &current_index, &plan).unwrap();

            // Verify `.gitattributes` (eol=crlf), materialized files, untouched subtree, and flags.
            assert_eq!(
                fs::read(fx.repo_dir.join("wide/file_0000.txt")).unwrap(),
                b"line1\r\nline2\r\n"
            );
            assert_eq!(
                fs::read(
                    fx.repo_dir
                        .join(format!("wide/file_{:04}.txt", file_count - 1))
                )
                .unwrap(),
                b"line1\r\nline2\r\n"
            );
            assert!(!fx.repo_dir.join("untouched").exists());

            let updated_idx = opened.repo.open_index().unwrap();
            let expanded = updated_idx
                .entry_by_path(BStr::new(b"wide/file_0000.txt"))
                .unwrap();
            assert_eq!(expanded.id, fx.file_blob);
            assert!(!expanded.flags.contains(Flags::SKIP_WORKTREE));
            let omitted = updated_idx
                .entry_by_path(BStr::new(b"untouched/deep.txt"))
                .unwrap();
            assert_eq!(omitted.id, fx.untouched_blob);
            assert!(omitted.flags.contains(Flags::SKIP_WORKTREE));

            stats
        };

        let small = run_expansion(64);
        let large = run_expansion(512);

        // Scaling N by 8x would grow quadratic scans by ~64x; cached decoded
        // lookups keep decodes linear (~8x) and comparisons O(N log N) (<16x).
        assert!(
            large.decoded_entries < small.decoded_entries * 9,
            "decoded_entries grew superlinearly: small={small:?}, large={large:?}"
        );
        assert!(
            large.lookup_comparisons < small.lookup_comparisons * 16,
            "lookup_comparisons grew quadratically: small={small:?}, large={large:?}"
        );
    }

    #[test]
    fn plan_sparse_transition_wide_contraction_avoids_quadratic_tree_decoding() {
        use crate::discovery::{OpenHooks, open_fail_closed};

        let file_count = 256;
        let fx = build_wide_sparse_fixture(file_count, false);
        fs::write(fx.repo_dir.join(".git/info/sparse-checkout"), b"/*\n!/*/\n").unwrap();

        let opened = open_fail_closed(&fx.repo_dir, &fx.env, &OpenHooks::default()).unwrap();
        let current_index = opened.repo.open_index().unwrap();
        let plan = plan_sparse_transition(
            &opened,
            &opened.repo,
            &fx.repo_dir,
            fx.tree_id,
            fx.tree_id,
            &current_index,
            false,
        )
        .unwrap();

        assert_eq!(plan.lookup_stats.tree_reads, 2);
        assert_eq!(plan.lookup_stats.decoded_entries, 2 + fx.wide_entry_count);
        // Binary search over ~257 entries uses at most ~10 comparisons per lookup.
        assert!(
            plan.lookup_stats.lookup_comparisons <= fx.wide_entry_count * 12,
            "unexpected lookup comparison count during wide contraction: {:?}",
            plan.lookup_stats
        );

        apply_sparse_plan(&opened, &fx.repo_dir, &current_index, &plan).unwrap();
        assert!(!fx.repo_dir.join("wide").exists());
        assert!(!fx.repo_dir.join("untouched").exists());

        let updated_idx = opened.repo.open_index().unwrap();
        let contracted = updated_idx
            .entry_by_path(BStr::new(b"wide/file_0000.txt"))
            .unwrap();
        assert!(contracted.flags.contains(Flags::SKIP_WORKTREE));
        let omitted = updated_idx
            .entry_by_path(BStr::new(b"untouched/deep.txt"))
            .unwrap();
        assert!(omitted.flags.contains(Flags::SKIP_WORKTREE));
    }

    #[test]
    fn tree_lookup_cache_wide_sibling_dirs_for_attributes_scales_subquadratically() {
        use gix::objs::tree::Entry as TreeEntryObj;

        let run_sibling_attrs = |dir_count: usize| -> TreeLookupStats {
            let tmp = tempfile::TempDir::new().unwrap();
            let mut repo = gix::init(tmp.path().join("repo")).unwrap();
            repo.objects.enable_object_memory();

            let file_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"body\n").unwrap();
            let root_attr =
                ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt text\n").unwrap();
            let parent_attr =
                ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt eol=lf\n").unwrap();
            let child_attr =
                ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt -text\n").unwrap();
            let upper_attr =
                ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt binary\n").unwrap();
            let missing_subtree_oid = gix::ObjectId::Sha1([0xef; 20]);

            let mut sibling_entries = Vec::with_capacity(dir_count + 2);
            sibling_entries.push(TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: ".gitattributes".into(),
                oid: parent_attr,
            });
            sibling_entries.push(TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "untouched".into(),
                oid: missing_subtree_oid,
            });

            let mut paths = Vec::with_capacity(dir_count);
            for i in 0..dir_count {
                let mut child_entries = vec![TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "leaf.txt".into(),
                    oid: file_blob,
                }];
                if i == 0 {
                    child_entries.push(TreeEntryObj {
                        mode: EntryKind::Blob.into(),
                        filename: ".gitattributes".into(),
                        oid: child_attr,
                    });
                } else if i == 1 {
                    child_entries.push(TreeEntryObj {
                        mode: EntryKind::Blob.into(),
                        filename: ".GITATTRIBUTES".into(),
                        oid: upper_attr,
                    });
                }
                let child_tree = write_raw_tree(&repo, child_entries);
                let dir_name = format!("d_{i:04}");
                paths.push(BString::from(format!("siblings/{dir_name}/leaf.txt")));
                sibling_entries.push(TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: dir_name.into(),
                    oid: child_tree,
                });
            }

            let sibling_entry_count = sibling_entries.len();
            let siblings_tree = write_raw_tree(&repo, sibling_entries);
            let root_tree = write_raw_tree(
                &repo,
                vec![
                    TreeEntryObj {
                        mode: EntryKind::Blob.into(),
                        filename: ".gitattributes".into(),
                        oid: root_attr,
                    },
                    TreeEntryObj {
                        mode: EntryKind::Tree.into(),
                        filename: "siblings".into(),
                        oid: siblings_tree,
                    },
                ],
            );

            // Case-sensitive attribute lookup.
            let mut cache = TreeLookupCache::new(&repo, root_tree, test_protect_options());
            let exact_idx = cache
                .build_attr_index(paths.iter().map(|p| p.as_bstr()), false)
                .unwrap();
            let exact_attrs: Vec<(BString, gix::ObjectId)> = exact_idx
                .entries()
                .iter()
                .map(|e| (e.path(&exact_idx).to_owned(), e.id))
                .collect();
            assert_eq!(
                exact_attrs,
                vec![
                    (BString::from(".gitattributes"), root_attr),
                    (BString::from("siblings/.gitattributes"), parent_attr),
                    (BString::from("siblings/d_0000/.gitattributes"), child_attr),
                ]
            );
            let stats = cache.stats;
            // Distinct visited tree OIDs: root (2), siblings (sibling_entry_count),
            // d_0000 (2), d_0001 (2), and one shared OID reused by d_0002.. (1).
            assert_eq!(stats.tree_reads, 5);
            assert_eq!(stats.decoded_entries, 2 + sibling_entry_count + 5);

            // Case-insensitive attribute lookup reuses cached decoded dirs with zero extra decodes.
            let fold_idx = cache
                .build_attr_index(paths.iter().map(|p| p.as_bstr()), true)
                .unwrap();
            let fold_attrs: Vec<(BString, gix::ObjectId)> = fold_idx
                .entries()
                .iter()
                .map(|e| (e.path(&fold_idx).to_owned(), e.id))
                .collect();
            assert_eq!(
                fold_attrs,
                vec![
                    (BString::from(".gitattributes"), root_attr),
                    (BString::from("siblings/.gitattributes"), parent_attr),
                    (BString::from("siblings/d_0000/.gitattributes"), child_attr),
                    (BString::from("siblings/d_0001/.GITATTRIBUTES"), upper_attr),
                ]
            );
            assert_eq!(cache.stats.tree_reads, stats.tree_reads);
            assert_eq!(cache.stats.decoded_entries, stats.decoded_entries);

            stats
        };

        let small = run_sibling_attrs(32);
        let large = run_sibling_attrs(256);

        assert!(
            large.decoded_entries < small.decoded_entries * 9,
            "sibling dir decoded_entries grew superlinearly: small={small:?}, large={large:?}"
        );
        assert!(
            large.lookup_comparisons < small.lookup_comparisons * 16,
            "sibling dir lookup_comparisons grew quadratically: small={small:?}, large={large:?}"
        );
    }

    #[test]
    fn tree_lookup_cache_preserves_exact_case_and_file_dir_distinction() {
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = gix::init(tmp.path().join("repo")).unwrap();
        repo.objects.enable_object_memory();

        let upper_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"UPPER\n").unwrap();
        let lower_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"lower\n").unwrap();
        let child_tree = write_raw_tree(
            &repo,
            vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "inside.txt".into(),
                oid: lower_blob,
            }],
        );
        let root_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "Case.txt".into(),
                    oid: upper_blob,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "case.txt".into(),
                    oid: lower_blob,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "dir".into(),
                    oid: child_tree,
                },
            ],
        );

        let mut cache = TreeLookupCache::new(&repo, root_tree, test_protect_options());
        assert_eq!(
            cache.lookup_leaf(BStr::new(b"Case.txt")).unwrap(),
            Some(TreeEntry {
                id: upper_blob,
                mode: Mode::FILE,
            })
        );
        assert_eq!(
            cache.lookup_leaf(BStr::new(b"case.txt")).unwrap(),
            Some(TreeEntry {
                id: lower_blob,
                mode: Mode::FILE,
            })
        );
        assert_eq!(cache.lookup_leaf(BStr::new(b"CASE.TXT")).unwrap(), None);
        // Directory entry is not returned as a leaf; file entry is not traversed as a directory.
        assert_eq!(cache.lookup_leaf(BStr::new(b"dir")).unwrap(), None);
        assert_eq!(
            cache.lookup_leaf(BStr::new(b"case.txt/nested")).unwrap(),
            None
        );
        assert_eq!(
            cache.lookup_leaf(BStr::new(b"dir/inside.txt")).unwrap(),
            Some(TreeEntry {
                id: lower_blob,
                mode: Mode::FILE,
            })
        );
        assert_eq!(cache.stats.tree_reads, 2);
        assert_eq!(cache.stats.decoded_entries, 4);
    }

    #[test]
    fn tree_lookup_cache_wide_shared_tree_decodes_once_per_oid_across_logical_paths() {
        use gix::objs::tree::Entry as TreeEntryObj;

        const DIR_COUNT: usize = 128;
        const LEAF_COUNT: usize = 256;

        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = gix::init(tmp.path().join("repo")).unwrap();
        repo.objects.enable_object_memory();

        let root_attr = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt text\n").unwrap();
        let group_attr =
            ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt eol=lf\n").unwrap();
        let shared_attr =
            ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt eol=crlf\n").unwrap();
        let upper_attr =
            ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"*.txt binary\n").unwrap();
        let exec_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"#!/bin/sh\n").unwrap();
        let file_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"payload\n").unwrap();
        let inner_blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"inner\n").unwrap();
        // Deliberately missing subtree OIDs: touching any of them would fail.
        let missing_root_sub = gix::ObjectId::Sha1([0xd1; 20]);
        let missing_group_sub = gix::ObjectId::Sha1([0xd2; 20]);
        let missing_shared_sub = gix::ObjectId::Sha1([0xd3; 20]);

        let inner_entries = vec![TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: "inner.txt".into(),
            oid: inner_blob,
        }];
        let inner_entry_count = inner_entries.len();
        let inner_tree = write_raw_tree(&repo, inner_entries);

        let mut shared_entries = Vec::with_capacity(LEAF_COUNT + 4);
        shared_entries.push(TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: ".gitattributes".into(),
            oid: shared_attr,
        });
        shared_entries.push(TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: ".GITATTRIBUTES".into(),
            oid: upper_attr,
        });
        shared_entries.push(TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: "nested".into(),
            oid: inner_tree,
        });
        shared_entries.push(TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: "untouched_child".into(),
            oid: missing_shared_sub,
        });
        for i in 0..LEAF_COUNT {
            let (mode, oid) = if i == 0 {
                (EntryKind::BlobExecutable.into(), exec_blob)
            } else {
                (EntryKind::Blob.into(), file_blob)
            };
            shared_entries.push(TreeEntryObj {
                mode,
                filename: format!("leaf_{i:04}.txt").into(),
                oid,
            });
        }
        let shared_entry_count = shared_entries.len();
        let shared_tree = write_raw_tree(&repo, shared_entries);

        let mut group_entries = Vec::with_capacity(DIR_COUNT + 2);
        group_entries.push(TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: ".gitattributes".into(),
            oid: group_attr,
        });
        group_entries.push(TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: "untouched_sibling".into(),
            oid: missing_group_sub,
        });
        for i in 0..DIR_COUNT {
            group_entries.push(TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: format!("d_{i:04}").into(),
                oid: shared_tree,
            });
        }
        let group_entry_count = group_entries.len();
        let group_tree = write_raw_tree(&repo, group_entries);

        let root_entries = vec![
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: ".gitattributes".into(),
                oid: root_attr,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "group".into(),
                oid: group_tree,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "untouched".into(),
                oid: missing_root_sub,
            },
        ];
        let root_entry_count = root_entries.len();
        let root_tree = write_raw_tree(&repo, root_entries);

        let mut cache = TreeLookupCache::new(&repo, root_tree, test_protect_options());

        // 1. Leaf lookups across all DIR_COUNT logical directories referencing `shared_tree`.
        let mut attr_paths = Vec::with_capacity(DIR_COUNT);
        for i in 0..DIR_COUNT {
            let leaf_idx = i % LEAF_COUNT;
            let leaf_path = BString::from(format!("group/d_{i:04}/leaf_{leaf_idx:04}.txt"));
            let expected = if leaf_idx == 0 {
                TreeEntry {
                    id: exec_blob,
                    mode: Mode::FILE_EXECUTABLE,
                }
            } else {
                TreeEntry {
                    id: file_blob,
                    mode: Mode::FILE,
                }
            };
            assert_eq!(
                cache.lookup_leaf(leaf_path.as_bstr()).unwrap(),
                Some(expected)
            );
            let missing_leaf = BString::from(format!("group/d_{i:04}/no_such_file.txt"));
            assert_eq!(cache.lookup_leaf(missing_leaf.as_bstr()).unwrap(), None);
            let dir_as_leaf = BString::from(format!("group/d_{i:04}/nested"));
            assert_eq!(cache.lookup_leaf(dir_as_leaf.as_bstr()).unwrap(), None);
            attr_paths.push(leaf_path);
        }

        // Only 3 distinct tree OIDs (`root`, `group`, `shared_tree`) were read and decoded.
        assert_eq!(cache.stats.tree_reads, 3);
        assert_eq!(
            cache.stats.decoded_entries,
            root_entry_count + group_entry_count + shared_entry_count
        );

        // 2. Attribute index at every logical path (case-sensitive and case-insensitive)
        //    reuses the single decoded `shared_tree` with zero extra reads/decodes.
        let exact_idx = cache
            .build_attr_index(attr_paths.iter().map(|p| p.as_bstr()), false)
            .unwrap();
        let exact_attrs: Vec<(BString, gix::ObjectId)> = exact_idx
            .entries()
            .iter()
            .map(|e| (e.path(&exact_idx).to_owned(), e.id))
            .collect();
        let mut expected_exact = Vec::with_capacity(DIR_COUNT + 2);
        expected_exact.push((BString::from(".gitattributes"), root_attr));
        expected_exact.push((BString::from("group/.gitattributes"), group_attr));
        for i in 0..DIR_COUNT {
            expected_exact.push((
                BString::from(format!("group/d_{i:04}/.gitattributes")),
                shared_attr,
            ));
        }
        assert_eq!(exact_attrs, expected_exact);
        assert_eq!(cache.stats.tree_reads, 3);
        assert_eq!(
            cache.stats.decoded_entries,
            root_entry_count + group_entry_count + shared_entry_count
        );

        let fold_idx = cache
            .build_attr_index(attr_paths.iter().map(|p| p.as_bstr()), true)
            .unwrap();
        let fold_attrs: Vec<(BString, gix::ObjectId)> = fold_idx
            .entries()
            .iter()
            .map(|e| (e.path(&fold_idx).to_owned(), e.id))
            .collect();
        let mut expected_fold = Vec::with_capacity(DIR_COUNT * 2 + 2);
        expected_fold.push((BString::from(".gitattributes"), root_attr));
        expected_fold.push((BString::from("group/.gitattributes"), group_attr));
        for i in 0..DIR_COUNT {
            expected_fold.push((
                BString::from(format!("group/d_{i:04}/.GITATTRIBUTES")),
                upper_attr,
            ));
            expected_fold.push((
                BString::from(format!("group/d_{i:04}/.gitattributes")),
                shared_attr,
            ));
        }
        assert_eq!(fold_attrs, expected_fold);
        assert_eq!(cache.stats.tree_reads, 3);
        assert_eq!(
            cache.stats.decoded_entries,
            root_entry_count + group_entry_count + shared_entry_count
        );

        // 3. Nested shared subtree (`group/d_{i:04}/nested/inner.txt`) decodes `inner_tree`
        //    only once across all DIR_COUNT logical paths.
        for i in 0..DIR_COUNT {
            let nested_path = BString::from(format!("group/d_{i:04}/nested/inner.txt"));
            assert_eq!(
                cache.lookup_leaf(nested_path.as_bstr()).unwrap(),
                Some(TreeEntry {
                    id: inner_blob,
                    mode: Mode::FILE,
                })
            );
        }
        assert_eq!(cache.stats.tree_reads, 4);
        assert_eq!(
            cache.stats.decoded_entries,
            root_entry_count + group_entry_count + shared_entry_count + inner_entry_count
        );
        // Binary search comparisons stay O(DIR_COUNT * (log(DIR_COUNT) + log(LEAF_COUNT))).
        assert!(
            cache.stats.lookup_comparisons <= DIR_COUNT * 64,
            "unexpected comparison count across shared tree lookups: {:?}",
            cache.stats
        );
    }

    #[test]
    fn plan_sparse_transition_wide_shared_trees_decodes_once_per_oid() {
        use crate::discovery::{OpenHooks, open_fail_closed};
        use gix::objs::tree::Entry as TreeEntryObj;

        const DIR_COUNT: usize = 64;
        const LEAF_COUNT: usize = 128;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let repo = gix::init(&repo_dir).unwrap();

        let file_blob = repo.write_blob(b"line1\nline2\n").unwrap().detach();
        let attrs_blob = repo.write_blob(b"*.txt text eol=crlf\n").unwrap().detach();
        let untouched_blob = repo.write_blob(b"untouched\n").unwrap().detach();
        let missing_root_sub = gix::ObjectId::Sha1([0xe1; 20]);
        let missing_child_sub = gix::ObjectId::Sha1([0xe2; 20]);

        let mut shared_entries = Vec::with_capacity(LEAF_COUNT + 2);
        shared_entries.push(TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: ".gitattributes".into(),
            oid: attrs_blob,
        });
        shared_entries.push(TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: "untouched_child".into(),
            oid: missing_child_sub,
        });
        for i in 0..LEAF_COUNT {
            shared_entries.push(TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: format!("file_{i:04}.txt").into(),
                oid: file_blob,
            });
        }
        let shared_entry_count = shared_entries.len();
        let shared_tree = write_raw_tree(&repo, shared_entries);

        let mut group_entries = Vec::with_capacity(DIR_COUNT);
        for i in 0..DIR_COUNT {
            group_entries.push(TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: format!("d_{i:04}").into(),
                oid: shared_tree,
            });
        }
        let group_entry_count = group_entries.len();
        let group_tree = write_raw_tree(&repo, group_entries);

        let root_tree = write_raw_tree(
            &repo,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "group".into(),
                    oid: group_tree,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "untouched".into(),
                    oid: missing_root_sub,
                },
            ],
        );

        let git_dir = repo.git_dir();
        let mut config = fs::read_to_string(git_dir.join("config")).unwrap();
        config.push_str("\n[core]\n\tsparseCheckout = true\n\tsparseCheckoutCone = true\n");
        fs::write(git_dir.join("config"), config).unwrap();
        fs::create_dir_all(git_dir.join("info")).unwrap();
        fs::write(git_dir.join("info/sparse-checkout"), b"/*\n!/*/\n/group/\n").unwrap();

        let mut idx_state = gix::index::State::new(repo.object_hash());
        idx_state.dangerously_push_entry(
            Stat::default(),
            untouched_blob,
            Flags::SKIP_WORKTREE | Flags::EXTENDED,
            Mode::FILE,
            BStr::new(b"untouched/deep.txt"),
        );
        for i in 0..DIR_COUNT {
            let attr_rel = format!("group/d_{i:04}/.gitattributes");
            let file_rel = format!("group/d_{i:04}/file_0000.txt");
            idx_state.dangerously_push_entry(
                Stat::default(),
                attrs_blob,
                Flags::SKIP_WORKTREE | Flags::EXTENDED,
                Mode::FILE,
                BStr::new(attr_rel.as_bytes()),
            );
            idx_state.dangerously_push_entry(
                Stat::default(),
                file_blob,
                Flags::SKIP_WORKTREE | Flags::EXTENDED,
                Mode::FILE,
                BStr::new(file_rel.as_bytes()),
            );
        }
        idx_state.sort_entries();
        let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
        idx_file
            .write(Default::default(), Default::default())
            .unwrap();

        let env = test_env(tmp.path());
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        let current_index = opened.repo.open_index().unwrap();
        let plan = plan_sparse_transition(
            &opened,
            &opened.repo,
            &repo_dir,
            root_tree,
            root_tree,
            &current_index,
            false,
        )
        .unwrap();

        // Only `root` (2), `group` (DIR_COUNT), and `shared_tree` (LEAF_COUNT + 2)
        // are read and decoded once across all DIR_COUNT logical directories.
        assert_eq!(plan.lookup_stats.tree_reads, 3);
        assert_eq!(
            plan.lookup_stats.decoded_entries,
            2 + group_entry_count + shared_entry_count
        );

        apply_sparse_plan(&opened, &repo_dir, &current_index, &plan).unwrap();

        let updated_idx = opened.repo.open_index().unwrap();
        for i in 0..DIR_COUNT {
            let rel = format!("group/d_{i:04}/file_0000.txt");
            assert_eq!(
                fs::read(repo_dir.join(&rel)).unwrap(),
                b"line1\r\nline2\r\n",
                "shared .gitattributes must apply at logical path {rel}"
            );
            let entry = updated_idx
                .entry_by_path(BStr::new(rel.as_bytes()))
                .unwrap();
            assert_eq!(entry.id, file_blob);
            assert!(!entry.flags.contains(Flags::SKIP_WORKTREE));
        }
        assert!(!repo_dir.join("untouched").exists());
        let omitted = updated_idx
            .entry_by_path(BStr::new(b"untouched/deep.txt"))
            .unwrap();
        assert_eq!(omitted.id, untouched_blob);
        assert!(omitted.flags.contains(Flags::SKIP_WORKTREE));
    }

    #[test]
    fn tree_lookup_cache_shared_tree_preserves_path_specific_validation_and_diagnostics() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = gix::init(tmp.path().join("repo")).unwrap();
        repo.objects.enable_object_memory();

        let protect = test_protect_options();
        let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"hello\n").unwrap();

        // 1. A shared tree OID containing valid and malformed entries referenced at
        //    two valid logical directories must emit path-specific diagnostics for each.
        let shared_with_bad_entries = write_raw_tree_bytes(
            &repo,
            &[
                (b"0100644", b".gitattributes", blob),
                (b"120000", b".gitmodules", blob),
                (b"0100644", b"bad_mode.txt", blob),
                (b"100644", b"ok.txt", blob),
            ],
        );
        let root_a = write_raw_tree_bytes(
            &repo,
            &[
                (b"40000", b"dir_a", shared_with_bad_entries),
                (b"40000", b"dir_b", shared_with_bad_entries),
            ],
        );

        let mut cache_a = TreeLookupCache::new(&repo, root_a, protect);
        assert_eq!(
            cache_a.lookup_leaf(BStr::new(b"dir_a/ok.txt")).unwrap(),
            Some(TreeEntry {
                id: blob,
                mode: Mode::FILE,
            })
        );
        assert_eq!(
            cache_a.lookup_leaf(BStr::new(b"dir_b/ok.txt")).unwrap(),
            Some(TreeEntry {
                id: blob,
                mode: Mode::FILE,
            })
        );
        assert_eq!(cache_a.stats.tree_reads, 2);

        let err_a = cache_a
            .lookup_leaf(BStr::new(b"dir_a/bad_mode.txt"))
            .unwrap_err()
            .to_string();
        assert!(
            err_a.contains("dir_a/bad_mode.txt") && err_a.contains("0100644"),
            "unexpected diagnostic for dir_a/bad_mode.txt: {err_a}"
        );
        let err_b = cache_a
            .lookup_leaf(BStr::new(b"dir_b/bad_mode.txt"))
            .unwrap_err()
            .to_string();
        assert!(
            err_b.contains("dir_b/bad_mode.txt") && err_b.contains("0100644"),
            "unexpected diagnostic for dir_b/bad_mode.txt: {err_b}"
        );
        let err_gm = cache_a
            .lookup_leaf(BStr::new(b"dir_b/.gitmodules"))
            .unwrap_err()
            .to_string();
        assert!(
            err_gm.contains("dir_b/.gitmodules"),
            "unexpected diagnostic for dir_b/.gitmodules: {err_gm}"
        );
        let err_attr = cache_a
            .build_attr_index([BStr::new(b"dir_b/ok.txt")], false)
            .unwrap_err()
            .to_string();
        assert!(
            err_attr.contains("dir_b/.gitattributes") && err_attr.contains("0100644"),
            "unexpected diagnostic for dir_b/.gitattributes: {err_attr}"
        );
        assert_eq!(cache_a.stats.tree_reads, 2);

        // 2. Warming the OID cache through a valid logical directory must NOT bypass
        //    parent-entry mode or protected-component validation at another logical path.
        let valid_shared = write_raw_tree_bytes(&repo, &[(b"100644", b"ok.txt", blob)]);
        let root_b = write_raw_tree_bytes(
            &repo,
            &[
                (b"40000", b".git", valid_shared),
                (b"040755", b"bad_mode", valid_shared),
                (b"40000", b"good", valid_shared),
                (b"240000", b"noncanon_mode", valid_shared),
            ],
        );

        let mut cache_b = TreeLookupCache::new(&repo, root_b, protect);
        assert_eq!(
            cache_b.lookup_leaf(BStr::new(b"good/ok.txt")).unwrap(),
            Some(TreeEntry {
                id: blob,
                mode: Mode::FILE,
            })
        );
        assert_eq!(cache_b.stats.tree_reads, 2);

        let err_dir_mode = cache_b
            .lookup_leaf(BStr::new(b"bad_mode/ok.txt"))
            .unwrap_err()
            .to_string();
        assert!(
            err_dir_mode.contains("bad_mode") && err_dir_mode.contains("040755"),
            "unexpected diagnostic for bad_mode: {err_dir_mode}"
        );
        let err_noncanon = cache_b
            .lookup_leaf(BStr::new(b"noncanon_mode/ok.txt"))
            .unwrap_err()
            .to_string();
        assert!(
            err_noncanon.contains("noncanon_mode") && err_noncanon.contains("240000"),
            "unexpected diagnostic for noncanon_mode: {err_noncanon}"
        );
        let err_dotgit = cache_b
            .lookup_leaf(BStr::new(b".git/ok.txt"))
            .unwrap_err()
            .to_string();
        assert!(
            err_dotgit.contains(".git"),
            "unexpected diagnostic for .git: {err_dotgit}"
        );
        assert_eq!(cache_b.stats.tree_reads, 2);
    }

    #[test]
    fn raw_validation_rejects_distinct_mode_tokens_with_same_decoded_fields() {
        use gix::objs::tree::EntryMode;

        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = gix::init(tmp.path().join("repo")).unwrap();
        repo.objects.enable_object_memory();

        let protect = test_protect_options();
        let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());
        let blob = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"payload\n").unwrap();
        let child_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"inside.txt", blob)]);
        let empty_idx = gix::index::State::new(repo.object_hash());

        let decode_mode = |token: &[u8]| {
            let mut with_space = token.to_vec();
            with_space.push(b' ');
            EntryMode::from_bytes(&with_space).expect("gix decodes this serialized mode token")
        };

        // 1. Leaf mode pairs whose distinct serialized spellings collapse to the
        //    exact same decoded `gix::objs::tree::EntryMode` (and `normalized()`).
        for (lhs_mode, rhs_mode) in [
            (b"100644" as &[u8], b"0100644" as &[u8]),
            (b"100644", b"300644"),
            (b"100755", b"0100755"),
            (b"100755", b"300755"),
            (b"120000", b"0120000"),
            (b"120000", b"320000"),
            (b"160000", b"0160000"),
            (b"160000", b"360000"),
            (b"100664", b"0100664"),
            (b"000000", b"0"),
        ] {
            assert_eq!(
                decode_mode(lhs_mode),
                decode_mode(rhs_mode),
                "test pair {:?} vs {:?} must share decoded EntryMode",
                BStr::new(lhs_mode),
                BStr::new(rhs_mode)
            );
            let lhs_tree = write_raw_tree_bytes(&repo, &[(lhs_mode, b"f.txt", blob)]);
            let rhs_tree = write_raw_tree_bytes(&repo, &[(rhs_mode, b"f.txt", blob)]);

            // Mode-only change on identical OID in either direction must fail closed.
            assert!(
                diff_tree_entries(&repo, lhs_tree, rhs_tree, protect).is_err(),
                "diff {:?} -> {:?} on same OID must fail closed",
                BStr::new(lhs_mode),
                BStr::new(rhs_mode)
            );
            assert!(
                diff_tree_entries(&repo, rhs_tree, lhs_tree, protect).is_err(),
                "diff {:?} -> {:?} on same OID must fail closed",
                BStr::new(rhs_mode),
                BStr::new(lhs_mode)
            );
            // Addition from empty tree, baseline check, and on-demand lookup must fail closed.
            assert!(diff_tree_entries(&repo, empty_tree, rhs_tree, protect).is_err());
            assert!(matches!(
                check_staged_vs_baseline(&repo, rhs_tree, &empty_idx, None, protect),
                Err(SparseMergeError::Other(_))
            ));
            assert!(
                TreeLookupCache::new(&repo, rhs_tree, protect)
                    .lookup_leaf(BStr::new(b"f.txt"))
                    .is_err()
            );
        }

        // 2. Tree mode pairs with the same decoded EntryMode (including `40000` vs
        //    `240000` which decodes to canonical non-zero-padded `40000`, and
        //    `040000` vs `0040000` which both decode to zero-padded `040000`).
        for (lhs_mode, rhs_mode) in [
            (b"40000" as &[u8], b"240000" as &[u8]),
            (b"040000", b"0040000"),
        ] {
            assert_eq!(decode_mode(lhs_mode), decode_mode(rhs_mode));
            let lhs_tree = write_raw_tree_bytes(&repo, &[(lhs_mode, b"sub", child_tree)]);
            let rhs_tree = write_raw_tree_bytes(&repo, &[(rhs_mode, b"sub", child_tree)]);

            assert!(
                diff_tree_entries(&repo, lhs_tree, rhs_tree, protect).is_err(),
                "tree mode diff {:?} -> {:?} on same subtree OID must fail closed",
                BStr::new(lhs_mode),
                BStr::new(rhs_mode)
            );
            assert!(
                diff_tree_entries(&repo, rhs_tree, lhs_tree, protect).is_err(),
                "tree mode diff {:?} -> {:?} on same subtree OID must fail closed",
                BStr::new(rhs_mode),
                BStr::new(lhs_mode)
            );
            assert!(matches!(
                check_staged_vs_baseline(&repo, rhs_tree, &empty_idx, None, protect),
                Err(SparseMergeError::Other(_))
            ));
            assert!(
                TreeLookupCache::new(&repo, rhs_tree, protect)
                    .lookup_leaf(BStr::new(b"sub/inside.txt"))
                    .is_err()
            );
        }

        // 3. On-demand `.gitattributes` lookup rejects same-decoded-mode spellings.
        for bad_attr_mode in [b"0100644" as &[u8], b"300644"] {
            assert_eq!(decode_mode(b"100644"), decode_mode(bad_attr_mode));
            let bad_attr_tree = write_raw_tree_bytes(
                &repo,
                &[
                    (bad_attr_mode, b".gitattributes", blob),
                    (b"100644", b"f.txt", blob),
                ],
            );
            assert!(
                TreeLookupCache::new(&repo, bad_attr_tree, protect)
                    .build_attr_index([BStr::new(b"f.txt")], false)
                    .is_err()
            );
        }
    }

    #[test]
    fn sparse_checkout_and_merge_reject_same_decoded_mode_spelling_without_mutating_state() {
        use crate::discovery::{OpenHooks, open_fail_closed};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let repo = gix::init(&repo_dir).unwrap();

        let blob_a = repo.write_blob(b"alpha\n").unwrap().detach();
        let blob_sub = repo.write_blob(b"sub\n").unwrap().detach();
        let sub_tree = write_raw_tree_bytes(&repo, &[(b"100644", b"nested.txt", blob_sub)]);
        let base_tree = write_raw_tree_bytes(
            &repo,
            &[(b"100644", b"a.txt", blob_a), (b"40000", b"sub", sub_tree)],
        );
        let sig = gix::actor::Signature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            time: gix::date::Time::new(1_700_000_000, 0),
        };
        let head_commit = repo
            .commit_as(
                sig.to_ref(&mut Default::default()),
                sig.to_ref(&mut Default::default()),
                "HEAD",
                "base\n",
                base_tree,
                gix::commit::NO_PARENT_IDS,
            )
            .unwrap()
            .detach();

        fs::write(repo_dir.join("a.txt"), b"alpha\n").unwrap();
        fs::create_dir_all(repo_dir.join("sub")).unwrap();
        fs::write(repo_dir.join("sub/nested.txt"), b"sub\n").unwrap();
        let mut idx_state = gix::index::State::new(repo.object_hash());
        idx_state.dangerously_push_entry(
            Stat::default(),
            blob_a,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"a.txt"),
        );
        idx_state.dangerously_push_entry(
            Stat::default(),
            blob_sub,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"sub/nested.txt"),
        );
        idx_state.sort_entries();
        let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
        idx_file
            .write(Default::default(), Default::default())
            .unwrap();
        let index_bytes_before = fs::read(repo.index_path()).unwrap();

        let env = test_env(tmp.path());
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        let bad_trees = [
            // Mode-only change `100644` -> `0100644` on identical OID.
            write_raw_tree_bytes(
                &opened.repo,
                &[(b"0100644", b"a.txt", blob_a), (b"40000", b"sub", sub_tree)],
            ),
            // Mode-only change `100644` -> `300644` on identical OID.
            write_raw_tree_bytes(
                &opened.repo,
                &[(b"300644", b"a.txt", blob_a), (b"40000", b"sub", sub_tree)],
            ),
            // Mode-only change `40000` -> `240000` on identical subtree OID.
            write_raw_tree_bytes(
                &opened.repo,
                &[(b"100644", b"a.txt", blob_a), (b"240000", b"sub", sub_tree)],
            ),
        ];

        for bad_tree in bad_trees {
            assert!(sparse_checkout_trees(&opened, base_tree, bad_tree).is_err());

            let bad_commit = opened
                .repo
                .write_object(&gix::objs::Commit {
                    tree: bad_tree,
                    parents: [head_commit].into(),
                    author: sig.clone(),
                    committer: sig.clone(),
                    encoding: None,
                    message: "bad mode spelling\n".into(),
                    extra_headers: Vec::new(),
                })
                .unwrap()
                .detach();
            assert!(merge_clean_into_index(&opened, bad_commit).is_err());

            // Index, checkout, HEAD, and merge state must remain completely untouched.
            assert_eq!(
                fs::read(opened.repo.index_path()).unwrap(),
                index_bytes_before
            );
            assert_eq!(
                fs::read_to_string(repo_dir.join("a.txt")).unwrap(),
                "alpha\n"
            );
            assert_eq!(
                fs::read_to_string(repo_dir.join("sub/nested.txt")).unwrap(),
                "sub\n"
            );
            assert_eq!(opened.repo.head_commit().unwrap().id, head_commit);
            assert!(!opened.git_dir.join("MERGE_HEAD").exists());
        }
    }

    #[test]
    fn validate_three_way_merge_inputs_skips_identical_subtrees_and_rejects_changed_entries() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut repo = gix::init(tmp.path().join("repo")).unwrap();
        repo.objects.enable_object_memory();

        let protect = test_protect_options();
        let blob_v1 = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"v1\n").unwrap();
        let blob_ours = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"ours\n").unwrap();
        let blob_theirs = ObjWrite::write_buf(&repo, gix::objs::Kind::Blob, b"theirs\n").unwrap();
        // Deliberately non-existent subtree OID shared identically across all three inputs.
        let missing_subtree_oid = gix::ObjectId::Sha1([0xbc; 20]);

        let base = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a.txt", blob_v1),
                (b"40000", b"untouched", missing_subtree_oid),
            ],
        );
        let ours_clean = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a.txt", blob_ours),
                (b"40000", b"untouched", missing_subtree_oid),
            ],
        );
        let theirs_clean = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a.txt", blob_v1),
                (b"100644", b"b.txt", blob_theirs),
                (b"40000", b"untouched", missing_subtree_oid),
            ],
        );
        let theirs_bad = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a.txt", blob_v1),
                (b"0100644", b"b.txt", blob_theirs),
                (b"40000", b"untouched", missing_subtree_oid),
            ],
        );

        // Clean divergent inputs skip `missing_subtree_oid` without reading it.
        validate_three_way_merge_inputs(
            &repo,
            MergeTreeIds {
                base,
                ours: ours_clean,
                theirs: theirs_clean,
            },
            protect,
        )
        .unwrap();

        // Malformed changed entry in `theirs` fails closed while still skipping `untouched`.
        assert!(
            validate_three_way_merge_inputs(
                &repo,
                MergeTreeIds {
                    base,
                    ours: ours_clean,
                    theirs: theirs_bad,
                },
                protect,
            )
            .is_err()
        );
    }

    #[test]
    fn divergent_three_way_merge_rejects_inputs_before_gix_normalization_without_mutating_state() {
        use crate::discovery::{OpenHooks, open_fail_closed};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let repo = gix::init(&repo_dir).unwrap();

        let base_lines = repo.write_blob(b"1\n2\n3\n4\n5\n6\n7\n").unwrap().detach();
        let our_lines = repo
            .write_blob(b"ours\n1\n2\n3\n4\n5\n6\n7\n")
            .unwrap()
            .detach();
        let their_lines = repo
            .write_blob(b"1\n2\n3\n4\n5\n6\n7\ntheirs\n")
            .unwrap()
            .detach();
        let blob_extra = repo.write_blob(b"extra\n").unwrap().detach();
        let empty_tree = gix::ObjectId::empty_tree(repo.object_hash());
        let expected_merged_blob = gix::objs::compute_hash(
            repo.object_hash(),
            gix::objs::Kind::Blob,
            b"ours\n1\n2\n3\n4\n5\n6\n7\ntheirs\n",
        )
        .unwrap();

        let sig = gix::actor::Signature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            time: gix::date::Time::new(1_700_000_000, 0),
        };
        let sub_v1 = write_raw_tree_bytes(&repo, &[(b"100644", b"x.txt", base_lines)]);
        let sub_v2 = write_raw_tree_bytes(&repo, &[(b"100644", b"x.txt", blob_extra)]);
        let base_tree = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a.txt", base_lines),
                (b"40000", b"sub", sub_v1),
            ],
        );
        let base_commit = repo
            .commit_as(
                sig.to_ref(&mut Default::default()),
                sig.to_ref(&mut Default::default()),
                "HEAD",
                "base\n",
                base_tree,
                gix::commit::NO_PARENT_IDS,
            )
            .unwrap()
            .detach();
        let our_tree = write_raw_tree_bytes(
            &repo,
            &[(b"100644", b"a.txt", our_lines), (b"40000", b"sub", sub_v1)],
        );
        let head_commit = repo
            .commit_as(
                sig.to_ref(&mut Default::default()),
                sig.to_ref(&mut Default::default()),
                "HEAD",
                "ours\n",
                our_tree,
                [base_commit],
            )
            .unwrap()
            .detach();

        fs::write(repo_dir.join("a.txt"), b"ours\n1\n2\n3\n4\n5\n6\n7\n").unwrap();
        fs::create_dir_all(repo_dir.join("sub")).unwrap();
        fs::write(repo_dir.join("sub/x.txt"), b"1\n2\n3\n4\n5\n6\n7\n").unwrap();
        let mut idx_state = gix::index::State::new(repo.object_hash());
        idx_state.dangerously_push_entry(
            Stat::default(),
            our_lines,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"a.txt"),
        );
        idx_state.dangerously_push_entry(
            Stat::default(),
            base_lines,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"sub/x.txt"),
        );
        idx_state.sort_entries();
        let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
        idx_file
            .write(Default::default(), Default::default())
            .unwrap();
        let index_bytes_before = fs::read(repo.index_path()).unwrap();

        let env = test_env(tmp.path());
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        // Each divergent `theirs` tree would be normalized into a clean canonical
        // merged tree by `gix_merge::tree` if input validation ran only on the result.
        let malformed_divergent_theirs = [
            // Noncanonical blob mode normalized to `100644` by `gix_merge::tree`.
            write_raw_tree_bytes(
                &opened.repo,
                &[
                    (b"100644", b"a.txt", their_lines),
                    (b"100664", b"b.txt", blob_extra),
                    (b"40000", b"sub", sub_v1),
                ],
            ),
            // Same-decoded-mode spelling `0100644` on the 3-way merged file itself.
            write_raw_tree_bytes(
                &opened.repo,
                &[
                    (b"0100644", b"a.txt", their_lines),
                    (b"40000", b"sub", sub_v1),
                ],
            ),
            // Raw filename with '/' that `gix_merge::tree` splits during `editor.upsert`.
            write_raw_tree_bytes(
                &opened.repo,
                &[
                    (b"100644", b"a.txt", their_lines),
                    (b"100644", b"foo/bar", blob_extra),
                    (b"40000", b"sub", sub_v1),
                ],
            ),
            // Empty `.git` directory dropped during merge tree normalization.
            write_raw_tree_bytes(
                &opened.repo,
                &[
                    (b"40000", b".git", empty_tree),
                    (b"100644", b"a.txt", their_lines),
                    (b"40000", b"sub", sub_v1),
                ],
            ),
            // Noncanonical tree mode (`040000` and `240000`) normalized to `40000`.
            write_raw_tree_bytes(
                &opened.repo,
                &[
                    (b"100644", b"a.txt", their_lines),
                    (b"040000", b"sub", sub_v2),
                ],
            ),
            write_raw_tree_bytes(
                &opened.repo,
                &[
                    (b"100644", b"a.txt", their_lines),
                    (b"240000", b"sub", sub_v2),
                ],
            ),
        ];

        for bad_theirs in malformed_divergent_theirs {
            let their_commit = opened
                .repo
                .write_object(&gix::objs::Commit {
                    tree: bad_theirs,
                    parents: [base_commit].into(),
                    author: sig.clone(),
                    committer: sig.clone(),
                    encoding: None,
                    message: "divergent malformed theirs\n".into(),
                    extra_headers: Vec::new(),
                })
                .unwrap()
                .detach();

            assert!(merge_clean_into_index(&opened, their_commit).is_err());
            assert!(
                opened
                    .repo
                    .try_find_object(expected_merged_blob)
                    .unwrap()
                    .is_none(),
                "merged blob must not be persisted when divergent input validation fails"
            );
            assert!(!opened.git_dir.join("MERGE_HEAD").exists());
            assert_eq!(
                fs::read(opened.repo.index_path()).unwrap(),
                index_bytes_before
            );
            assert_eq!(
                fs::read_to_string(repo_dir.join("a.txt")).unwrap(),
                "ours\n1\n2\n3\n4\n5\n6\n7\n"
            );
            assert_eq!(
                fs::read_to_string(repo_dir.join("sub/x.txt")).unwrap(),
                "1\n2\n3\n4\n5\n6\n7\n"
            );
            assert!(!repo_dir.join("b.txt").exists());
            assert!(!repo_dir.join("foo").exists());
            assert_eq!(opened.repo.head_commit().unwrap().id, head_commit);
        }
    }

    #[test]
    fn divergent_three_way_merge_rejects_malformed_base_entry_normalized_by_ours() {
        use crate::discovery::{OpenHooks, open_fail_closed};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let repo = gix::init(&repo_dir).unwrap();

        let blob_a_v1 = repo.write_blob(b"a1\n").unwrap().detach();
        let blob_a_v2 = repo.write_blob(b"a2\n").unwrap().detach();
        let blob_b = repo.write_blob(b"b\n").unwrap().detach();
        let sig = gix::actor::Signature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            time: gix::date::Time::new(1_700_000_000, 0),
        };

        // Base has noncanonical mode `100664` on `b.txt`; `ours` normalized it to
        // `100644`, while `theirs` modified `a.txt` and kept `b.txt` unchanged.
        let base_tree = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a.txt", blob_a_v1),
                (b"100664", b"b.txt", blob_b),
            ],
        );
        let base_commit = repo
            .commit_as(
                sig.to_ref(&mut Default::default()),
                sig.to_ref(&mut Default::default()),
                "HEAD",
                "base\n",
                base_tree,
                gix::commit::NO_PARENT_IDS,
            )
            .unwrap()
            .detach();
        let our_tree = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a.txt", blob_a_v1),
                (b"100644", b"b.txt", blob_b),
            ],
        );
        let head_commit = repo
            .commit_as(
                sig.to_ref(&mut Default::default()),
                sig.to_ref(&mut Default::default()),
                "HEAD",
                "ours\n",
                our_tree,
                [base_commit],
            )
            .unwrap()
            .detach();
        let their_tree = write_raw_tree_bytes(
            &repo,
            &[
                (b"100644", b"a.txt", blob_a_v2),
                (b"100664", b"b.txt", blob_b),
            ],
        );
        let their_commit = repo
            .write_object(&gix::objs::Commit {
                tree: their_tree,
                parents: [base_commit].into(),
                author: sig.clone(),
                committer: sig.clone(),
                encoding: None,
                message: "theirs\n".into(),
                extra_headers: Vec::new(),
            })
            .unwrap()
            .detach();

        fs::write(repo_dir.join("a.txt"), b"a1\n").unwrap();
        fs::write(repo_dir.join("b.txt"), b"b\n").unwrap();
        let mut idx_state = gix::index::State::new(repo.object_hash());
        idx_state.dangerously_push_entry(
            Stat::default(),
            blob_a_v1,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"a.txt"),
        );
        idx_state.dangerously_push_entry(
            Stat::default(),
            blob_b,
            Flags::empty(),
            Mode::FILE,
            BStr::new(b"b.txt"),
        );
        idx_state.sort_entries();
        let mut idx_file = gix::index::File::from_state(idx_state, repo.index_path());
        idx_file
            .write(Default::default(), Default::default())
            .unwrap();
        let index_bytes_before = fs::read(repo.index_path()).unwrap();

        let env = test_env(tmp.path());
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();

        assert!(merge_clean_into_index(&opened, their_commit).is_err());
        assert!(!opened.git_dir.join("MERGE_HEAD").exists());
        assert_eq!(
            fs::read(opened.repo.index_path()).unwrap(),
            index_bytes_before
        );
        assert_eq!(fs::read_to_string(repo_dir.join("a.txt")).unwrap(), "a1\n");
        assert_eq!(fs::read_to_string(repo_dir.join("b.txt")).unwrap(), "b\n");
        assert_eq!(opened.repo.head_commit().unwrap().id, head_commit);
    }
}
