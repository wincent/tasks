use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat};
use gix::objs::tree::EntryKind;

use super::{MergeTreeIds, SparseMergeError, TreeDiffEntry, TreeEntry};

pub(super) fn join_entry_path(prefix: &BStr, name: &BStr) -> BString {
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
pub(super) fn diff_tree_entries(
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
pub(super) fn validate_three_way_merge_inputs(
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
pub(super) struct TreeLookupStats {
    pub(super) tree_reads: usize,
    pub(super) decoded_entries: usize,
    pub(super) lookup_comparisons: usize,
}

/// On-demand cached directory reader for a single target tree.
/// Reads and decodes each visited tree object ID once (iteratively, without
/// call-stack recursion) and reuses binary-searchable decoded entries across
/// logical directories sharing the same tree OID, while preserving
/// path-specific resolution, validation, and diagnostics for leaf, subtree,
/// and `.gitattributes` lookups.
pub(super) struct TreeLookupCache<'repo> {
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
    pub(super) stats: TreeLookupStats,
}

impl<'repo> TreeLookupCache<'repo> {
    pub(super) fn new(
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

    pub(super) fn lookup_leaf(
        &mut self,
        path: &BStr,
    ) -> Result<Option<TreeEntry>, SparseMergeError> {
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
    pub(super) fn build_attr_index<'p>(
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
pub(super) fn check_staged_vs_baseline(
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
