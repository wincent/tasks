use std::collections::{HashMap, HashSet, VecDeque};

use gix::bstr::{BStr, ByteSlice};
use gix::objs::{CommitRef, TreeRefIter, tree::EntryKind};

use crate::discovery::OpenedRepository;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: String,
    pub id: gix::ObjectId,
    pub mode: u32,
    pub invalid_utf8: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeChange {
    pub before: Option<TreeEntry>,
    pub after: Option<TreeEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub tree: gix::ObjectId,
    pub parents: Vec<gix::ObjectId>,
    pub committer_unix_secs: i64,
}

/// Read tree ID, parent IDs, and UTC committer timestamp directly from the ODB.
/// Rejects shallow boundaries (matches `CommitInfo` in Go `history.go`).
pub fn commit_info(
    opened: &OpenedRepository,
    revision: gix::ObjectId,
) -> Result<CommitInfo, String> {
    if let Ok(Some(shallow)) = opened.repo.shallow_commits() {
        if shallow.binary_search(&revision).is_ok() {
            return Err(format!("shallow history at {revision}"));
        }
    }
    let obj = opened
        .repo
        .find_object(revision)
        .map_err(|e| format!("lookup history commit: {e}"))?;
    let hash_kind = opened.repo.object_hash();
    let commit = CommitRef::from_bytes(&obj.data, hash_kind)
        .map_err(|e| format!("parse history commit: {e}"))?;
    let parents: Vec<gix::ObjectId> = commit.parents().collect();
    let tree = commit.tree();
    let time = commit
        .committer()
        .map_err(|e| format!("parse committer: {e}"))?
        .seconds();
    Ok(CommitInfo {
        tree,
        parents,
        committer_unix_secs: time,
    })
}

/// Compare two raw tree objects by entry without descending into subtrees.
/// Replaces 530 LOC of C (`task_raw_tree_changes` + LRU cache + slab decoder in `history.go`)
/// using `gix_object::TreeRefIter` zero-copy raw byte iteration.
pub fn tree_changes(
    opened: &OpenedRepository,
    before: Option<gix::ObjectId>,
    after: Option<gix::ObjectId>,
    limit: usize,
) -> Result<(Vec<TreeChange>, bool), String> {
    if before == after {
        return Ok((Vec::new(), true));
    }
    let before_buf = match before {
        Some(id) => Some(load_raw_tree(opened, id)?),
        None => None,
    };
    let after_buf = match after {
        Some(id) => Some(load_raw_tree(opened, id)?),
        None => None,
    };

    let hash_kind = opened.repo.object_hash();
    let mut bi = before_buf
        .as_deref()
        .map(|b| TreeRefIter::from_bytes(b, hash_kind))
        .into_iter()
        .flatten()
        .peekable();
    let mut ai = after_buf
        .as_deref()
        .map(|b| TreeRefIter::from_bytes(b, hash_kind))
        .into_iter()
        .flatten()
        .peekable();

    let mut changes = Vec::new();
    loop {
        match (bi.peek(), ai.peek()) {
            (None, None) => return Ok((changes, true)),
            (Some(Err(_)), _) => {
                let err = bi.next().unwrap().unwrap_err();
                return Err(format!("parse before tree: {err}"));
            }
            (_, Some(Err(_))) => {
                let err = ai.next().unwrap().unwrap_err();
                return Err(format!("parse after tree: {err}"));
            }
            (Some(Ok(be)), Some(Ok(ae))) => {
                let ord = cmp_tree_entries(
                    be.filename,
                    be.mode.is_tree(),
                    ae.filename,
                    ae.mode.is_tree(),
                );
                match ord {
                    std::cmp::Ordering::Equal => {
                        let be = bi.next().unwrap().unwrap();
                        let ae = ai.next().unwrap().unwrap();
                        if be.oid != ae.oid || be.mode != ae.mode {
                            if limit > 0 && changes.len() >= limit {
                                return Ok((Vec::new(), false));
                            }
                            changes.push(TreeChange {
                                before: Some(raw_to_entry(be)),
                                after: Some(raw_to_entry(ae)),
                            });
                        }
                    }
                    std::cmp::Ordering::Less => {
                        let be = bi.next().unwrap().unwrap();
                        if limit > 0 && changes.len() >= limit {
                            return Ok((Vec::new(), false));
                        }
                        changes.push(TreeChange {
                            before: Some(raw_to_entry(be)),
                            after: None,
                        });
                    }
                    std::cmp::Ordering::Greater => {
                        let ae = ai.next().unwrap().unwrap();
                        if limit > 0 && changes.len() >= limit {
                            return Ok((Vec::new(), false));
                        }
                        changes.push(TreeChange {
                            before: None,
                            after: Some(raw_to_entry(ae)),
                        });
                    }
                }
            }
            (Some(Ok(_)), None) => {
                let be = bi.next().unwrap().unwrap();
                if limit > 0 && changes.len() >= limit {
                    return Ok((Vec::new(), false));
                }
                changes.push(TreeChange {
                    before: Some(raw_to_entry(be)),
                    after: None,
                });
            }
            (None, Some(Ok(_))) => {
                let ae = ai.next().unwrap().unwrap();
                if limit > 0 && changes.len() >= limit {
                    return Ok((Vec::new(), false));
                }
                changes.push(TreeChange {
                    before: None,
                    after: Some(raw_to_entry(ae)),
                });
            }
        }
    }
}

/// Git tree sort order: tree entries compare as if followed by `'/'`.
fn cmp_tree_entries(a: &BStr, a_tree: bool, b: &BStr, b_tree: bool) -> std::cmp::Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let min_len = ab.len().min(bb.len());
    match ab[..min_len].cmp(&bb[..min_len]) {
        std::cmp::Ordering::Equal => {
            let ca = if ab.len() > min_len {
                ab[min_len]
            } else if a_tree {
                b'/'
            } else {
                0
            };
            let cb = if bb.len() > min_len {
                bb[min_len]
            } else if b_tree {
                b'/'
            } else {
                0
            };
            ca.cmp(&cb)
        }
        other => other,
    }
}

fn load_raw_tree(opened: &OpenedRepository, id: gix::ObjectId) -> Result<Vec<u8>, String> {
    let obj = opened
        .repo
        .find_object(id)
        .map_err(|e| format!("load tree {id}: {e}"))?;
    if obj.kind != gix::objs::Kind::Tree {
        return Err(format!("expected tree object, got {:?}", obj.kind));
    }
    Ok(obj.detach().data)
}

fn raw_to_entry(e: gix::objs::tree::EntryRef<'_>) -> TreeEntry {
    let (name, invalid_utf8) = match std::str::from_utf8(e.filename.as_bytes()) {
        Ok(s) => (s.to_owned(), false),
        Err(_) => (e.filename.to_str_lossy().into_owned(), true),
    };
    TreeEntry {
        name,
        id: e.oid.to_owned(),
        mode: e.mode.value() as u32,
        invalid_utf8,
    }
}

/// Walk the commit DAG from `tips` and collect all deduplicated non-tree paths
/// under `directory` up to `depth` levels deep (including deleted files and
/// both sides of merges), deduplicating already-visited root and subtrees.
/// Replaces 654 LOC of Go + C (`history_paths.go` + `task_byteset` + `raw_tree.h`).
pub fn history_paths_unsorted(
    opened: &OpenedRepository,
    tips: &[gix::ObjectId],
    directory: &str,
    depth: usize,
) -> Result<Vec<String>, String> {
    if directory.contains('\0') {
        return Err("directory contains NUL".to_string());
    }
    let dir_parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();

    let mut seen_commits: HashSet<gix::ObjectId> = HashSet::new();
    let mut seen_roots: HashSet<gix::ObjectId> = HashSet::new();
    let mut seen_subtrees: HashSet<(gix::ObjectId, String, usize)> = HashSet::new();
    let mut paths: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<gix::ObjectId> = VecDeque::new();

    for &tip in tips {
        if seen_commits.insert(tip) {
            queue.push_back(tip);
        }
    }

    let hash_kind = opened.repo.object_hash();
    while let Some(commit_id) = queue.pop_front() {
        let obj = opened
            .repo
            .find_object(commit_id)
            .map_err(|e| format!("read historical commit {commit_id}: {e}"))?;
        let commit = CommitRef::from_bytes(&obj.data, hash_kind)
            .map_err(|e| format!("parse historical commit {commit_id}: {e}"))?;
        let root_tree_id = commit.tree();
        for parent in commit.parents() {
            if seen_commits.insert(parent) {
                queue.push_back(parent);
            }
        }
        if !seen_roots.insert(root_tree_id) {
            continue;
        }
        // Navigate to `directory` subtree (if specified).
        let Some(target_tree) = descend_tree_optional(opened, root_tree_id, &dir_parts)? else {
            continue;
        };
        let prefix = dir_parts.join("/");
        collect_tree_paths(
            opened,
            target_tree,
            &prefix,
            depth,
            &mut seen_subtrees,
            &mut paths,
        )?;
    }

    Ok(paths.into_iter().collect())
}

fn descend_tree_optional(
    opened: &OpenedRepository,
    mut tree_id: gix::ObjectId,
    parts: &[&str],
) -> Result<Option<gix::ObjectId>, String> {
    let hash_kind = opened.repo.object_hash();
    for &part in parts {
        let raw = load_raw_tree(opened, tree_id)?;
        let mut next = None;
        for entry in TreeRefIter::from_bytes(&raw, hash_kind) {
            let entry = entry.map_err(|e| format!("parse tree entry: {e}"))?;
            if entry.filename == part.as_bytes().as_bstr() {
                if entry.mode.is_tree() {
                    next = Some(entry.oid.to_owned());
                }
                break;
            }
        }
        match next {
            Some(id) => tree_id = id,
            None => return Ok(None),
        }
    }
    Ok(Some(tree_id))
}

fn collect_tree_paths(
    opened: &OpenedRepository,
    tree_id: gix::ObjectId,
    prefix: &str,
    remaining_depth: usize,
    seen_subtrees: &mut HashSet<(gix::ObjectId, String, usize)>,
    out: &mut HashSet<String>,
) -> Result<(), String> {
    if !seen_subtrees.insert((tree_id, prefix.to_owned(), remaining_depth)) {
        return Ok(());
    }
    let raw = load_raw_tree(opened, tree_id)?;
    for entry in TreeRefIter::from_bytes(&raw, opened.repo.object_hash()) {
        let entry = entry.map_err(|e| format!("parse tree entry: {e}"))?;
        let name = entry.filename.to_str_lossy();
        let full = if prefix.is_empty() {
            name.into_owned()
        } else {
            format!("{prefix}/{name}")
        };
        if entry.mode.is_tree() {
            if remaining_depth > 0 {
                collect_tree_paths(
                    opened,
                    entry.oid.to_owned(),
                    &full,
                    remaining_depth - 1,
                    seen_subtrees,
                    out,
                )?;
            }
        } else {
            out.insert(full);
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct HistoryRecordRequest {
    pub bucket: String,
    pub prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRecordResult {
    pub entry: Option<TreeEntry>,
    pub err: Option<String>,
}

fn validate_history_prefix(prefix: &str) -> Result<(), String> {
    if prefix.contains('\0') {
        return Err("Git argument contains NUL".to_string());
    }
    if prefix.contains('/') {
        return Err(format!(
            "ticket filename prefix must not contain '/': {prefix:?}"
        ));
    }
    Ok(())
}

/// Ticket record filename predicate: starts with `prefix`, ends with `.md`,
/// and has at least one non-empty character between them.
fn matches_ticket_filename(name: &str, prefix: &str) -> bool {
    name.len() > prefix.len() + 3 && name.starts_with(prefix) && name.ends_with(".md")
}

/// Search immediate root and optional archive `bucket` for a unique ticket
/// matching `prefix` + nonempty title + `.md`.
/// Replaces `HistoryRecord`, `HistoryRecords`, and `TreeTicketEntries`
/// (651 LOC of Go + C in `history_lookup.go`).
pub fn history_record(
    opened: &OpenedRepository,
    root_tree_id: gix::ObjectId,
    bucket: &str,
    prefix: &str,
) -> Result<Option<TreeEntry>, String> {
    validate_history_prefix(prefix)?;
    let mut results = history_records(
        opened,
        root_tree_id,
        &[HistoryRecordRequest {
            bucket: bucket.to_owned(),
            prefix: prefix.to_owned(),
        }],
    )?;
    let res = results.pop().unwrap();
    if let Some(err) = res.err {
        Err(err)
    } else {
        Ok(res.entry)
    }
}

struct DecodedTreeEntry {
    entry: TreeEntry,
    /// Original raw filename bytes when `entry.invalid_utf8` is true, so binary
    /// search compares against the exact Git tree sort key without allocating
    /// in the common valid-UTF-8 case.
    raw_name: Option<Box<[u8]>>,
}

impl DecodedTreeEntry {
    fn raw_name(&self) -> &[u8] {
        self.raw_name
            .as_deref()
            .unwrap_or(self.entry.name.as_bytes())
    }

    fn is_tree(&self) -> bool {
        self.entry.mode == 0o040000
    }
}

fn scan_entries(
    entries: &[DecodedTreeEntry],
    prefix: &str,
    found: &mut Option<TreeEntry>,
    err: &mut Option<String>,
) {
    debug_assert!(!prefix.contains('/') && !prefix.contains('\0'));
    let prefix_bytes = prefix.as_bytes();
    let prefix_bstr = prefix_bytes.as_bstr();
    let start = entries.partition_point(|e| {
        cmp_tree_entries(e.raw_name().as_bstr(), e.is_tree(), prefix_bstr, false)
            == std::cmp::Ordering::Less
    });
    for e in &entries[start..] {
        if !e.raw_name().starts_with(prefix_bytes) {
            break;
        }
        if !matches_ticket_filename(&e.entry.name, prefix) {
            continue;
        }
        if found.is_some() {
            *err = Some("ambiguous committed record".to_string());
            return;
        }
        if e.entry.mode != 0o100644 && e.entry.mode != 0o100755 {
            *err = Some("not a regular committed record".to_string());
            return;
        }
        *found = Some(e.entry.clone());
    }
}

/// Batch version of `history_record`, caching decoded bucket trees across requests.
pub fn history_records(
    opened: &OpenedRepository,
    root_tree_id: gix::ObjectId,
    requests: &[HistoryRecordRequest],
) -> Result<Vec<HistoryRecordResult>, String> {
    let root_entries = decode_tree_entries(opened, root_tree_id)?;
    let mut bucket_cache: HashMap<String, Result<Option<Vec<DecodedTreeEntry>>, String>> =
        HashMap::new();
    let mut results = Vec::with_capacity(requests.len());

    for req in requests {
        if let Err(e) = validate_history_prefix(&req.prefix) {
            results.push(HistoryRecordResult {
                entry: None,
                err: Some(e),
            });
            continue;
        }
        let mut found: Option<TreeEntry> = None;
        let mut err: Option<String> = None;

        scan_entries(&root_entries, &req.prefix, &mut found, &mut err);
        if err.is_none() && !req.bucket.is_empty() {
            let bucket_res = bucket_cache
                .entry(req.bucket.clone())
                .or_insert_with(|| resolve_bucket_tree(opened, root_tree_id, &req.bucket));
            match bucket_res {
                Ok(Some(bucket_entries)) => {
                    scan_entries(bucket_entries, &req.prefix, &mut found, &mut err);
                }
                Ok(None) => {}
                Err(e) => err = Some(e.clone()),
            }
        }

        results.push(HistoryRecordResult {
            entry: if err.is_some() { None } else { found },
            err,
        });
    }
    Ok(results)
}

fn collect_matching_ticket_entries(
    opened: &OpenedRepository,
    tree_id: gix::ObjectId,
    bucket_prefix: Option<&str>,
    prefix: &str,
    out: &mut Vec<TreeEntry>,
) -> Result<(), String> {
    let raw = load_raw_tree(opened, tree_id)?;
    let prefix_bytes = prefix.as_bytes();
    for e in TreeRefIter::from_bytes(&raw, opened.repo.object_hash()) {
        let e = e.map_err(|err| format!("parse tree: {err}"))?;
        let raw_name = e.filename.as_bytes();
        if raw_name.len() > prefix_bytes.len() + 3
            && raw_name.starts_with(prefix_bytes)
            && raw_name.ends_with(b".md")
        {
            let (name, invalid_utf8) = match std::str::from_utf8(raw_name) {
                Ok(s) => (s.to_owned(), false),
                Err(_) => (e.filename.to_str_lossy().into_owned(), true),
            };
            let full_name = match bucket_prefix {
                Some(b) => format!("{b}/{name}"),
                None => name,
            };
            out.push(TreeEntry {
                name: full_name,
                id: e.oid.to_owned(),
                mode: e.mode.value() as u32,
                invalid_utf8,
            });
        }
    }
    Ok(())
}

/// Return all matching entries (including duplicates and non-regular modes)
/// across root and `bucket` with bucket-prefixed paths.
pub fn tree_ticket_entries(
    opened: &OpenedRepository,
    revision: gix::ObjectId,
    bucket: &str,
    prefix: &str,
) -> Result<Vec<TreeEntry>, String> {
    validate_history_prefix(prefix)?;
    let root_tree_id = opened
        .repo
        .find_commit(revision)
        .map_err(|e| format!("lookup commit: {e}"))?
        .tree_id()
        .map_err(|e| format!("read commit tree: {e}"))?
        .detach();
    let mut out = Vec::new();
    collect_matching_ticket_entries(opened, root_tree_id, None, prefix, &mut out)?;
    if !bucket.is_empty() {
        if let Some(bucket_tree_id) = resolve_bucket_tree_id(opened, root_tree_id, bucket)? {
            collect_matching_ticket_entries(
                opened,
                bucket_tree_id,
                Some(bucket),
                prefix,
                &mut out,
            )?;
        }
    }
    Ok(out)
}

fn decode_tree_entries(
    opened: &OpenedRepository,
    tree_id: gix::ObjectId,
) -> Result<Vec<DecodedTreeEntry>, String> {
    let raw = load_raw_tree(opened, tree_id)?;
    let mut entries = Vec::new();
    for e in TreeRefIter::from_bytes(&raw, opened.repo.object_hash()) {
        let e = e.map_err(|err| format!("parse tree: {err}"))?;
        let raw_bytes = e.filename.as_bytes();
        let entry = raw_to_entry(e);
        let raw_name = entry.invalid_utf8.then(|| raw_bytes.into());
        entries.push(DecodedTreeEntry { entry, raw_name });
    }
    Ok(entries)
}

fn resolve_bucket_tree_id(
    opened: &OpenedRepository,
    mut tree_id: gix::ObjectId,
    bucket: &str,
) -> Result<Option<gix::ObjectId>, String> {
    let hash_kind = opened.repo.object_hash();
    let mut walked = String::new();
    for part in bucket.split('/').filter(|p| !p.is_empty()) {
        if !walked.is_empty() {
            walked.push('/');
        }
        walked.push_str(part);
        let raw = load_raw_tree(opened, tree_id)?;
        let mut found = None;
        for e in TreeRefIter::from_bytes(&raw, hash_kind) {
            let e = e.map_err(|err| format!("parse tree: {err}"))?;
            if e.filename == part.as_bytes().as_bstr() {
                if e.mode.kind() != EntryKind::Tree {
                    if walked == "archive" {
                        return Err(format!(
                            "archive directory is obstructed in tasks: {walked}"
                        ));
                    }
                    return Err(format!(
                        "expected a directory in the committed tree: {walked:?}"
                    ));
                }
                found = Some(e.oid.to_owned());
                break;
            }
        }
        match found {
            Some(id) => tree_id = id,
            None => return Ok(None),
        }
    }
    Ok(Some(tree_id))
}

fn resolve_bucket_tree(
    opened: &OpenedRepository,
    root_tree_id: gix::ObjectId,
    bucket: &str,
) -> Result<Option<Vec<DecodedTreeEntry>>, String> {
    match resolve_bucket_tree_id(opened, root_tree_id, bucket)? {
        Some(id) => Ok(Some(decode_tree_entries(opened, id)?)),
        None => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Topic blob scanner (replaces 369 LOC of Go + C in `topic_blobs.go` + `utf8.h`)
// ---------------------------------------------------------------------------

pub const TOPIC_BLOB_INVALID_UTF8: u8 = 1 << 0;
pub const TOPIC_BLOB_CONFLICT_MARKER: u8 = 1 << 1;
pub const TOPIC_BLOB_TOPIC_HEADER: u8 = 1 << 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicBlobMatch {
    pub index: usize,
    pub flags: u8,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct TopicBlobScan {
    pub matches: Vec<TopicBlobMatch>,
    pub failed_index: Option<usize>,
    pub failed_err: Option<String>,
}

/// Direct in-process ODB scan over a batch of blob OIDs: validates UTF-8,
/// checks for merge conflict markers (`<<<<<<<`), and checks the preamble
/// before `\n## ` for a `Topic:` header line. Clean `TOPIC_BLOB_TOPIC_HEADER`
/// matches retain only the preamble slice; errors preserve all earlier matches.
pub fn scan_topic_blobs(opened: &OpenedRepository, ids: &[gix::ObjectId]) -> TopicBlobScan {
    let mut matches = Vec::new();
    for (idx, &id) in ids.iter().enumerate() {
        let obj = match opened.repo.find_object(id) {
            Ok(o) => o,
            Err(e) => {
                return TopicBlobScan {
                    matches,
                    failed_index: Some(idx),
                    failed_err: Some(format!("read topic blob {id}: {e}")),
                };
            }
        };
        if obj.kind != gix::objs::Kind::Blob {
            return TopicBlobScan {
                matches,
                failed_index: Some(idx),
                failed_err: Some(format!("expected blob for {id}, got {:?}", obj.kind)),
            };
        }
        let data = obj.data.as_slice();
        let mut flags = 0u8;
        if std::str::from_utf8(data).is_err() {
            flags |= TOPIC_BLOB_INVALID_UTF8;
        }
        if data.find(b"<<<<<<<").is_some() {
            flags |= TOPIC_BLOB_CONFLICT_MARKER;
        }
        let preamble_end = data.find(b"\n## ").unwrap_or(data.len());
        let preamble = &data[..preamble_end];
        if preamble.starts_with(b"Topic:") || preamble.find(b"\nTopic:").is_some() {
            flags |= TOPIC_BLOB_TOPIC_HEADER;
        }
        if flags != 0 {
            let copied = if flags == TOPIC_BLOB_TOPIC_HEADER {
                preamble.to_vec()
            } else {
                obj.detach().data
            };
            matches.push(TopicBlobMatch {
                index: idx,
                flags,
                data: copied,
            });
        }
    }
    TopicBlobScan {
        matches,
        failed_index: None,
        failed_err: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_oid(byte: u8) -> gix::ObjectId {
        gix::ObjectId::from_bytes_or_panic(&[byte; 20])
    }

    fn decoded_entry(raw_name: &[u8], mode: u32, id_byte: u8) -> DecodedTreeEntry {
        let (name, invalid_utf8, stored_raw) = match std::str::from_utf8(raw_name) {
            Ok(s) => (s.to_owned(), false, None),
            Err(_) => (
                raw_name.as_bstr().to_str_lossy().into_owned(),
                true,
                Some(raw_name.into()),
            ),
        };
        DecodedTreeEntry {
            entry: TreeEntry {
                name,
                id: dummy_oid(id_byte),
                mode,
                invalid_utf8,
            },
            raw_name: stored_raw,
        }
    }

    fn sort_git_tree_order(entries: &mut [DecodedTreeEntry]) {
        entries.sort_by(|a, b| {
            cmp_tree_entries(
                a.raw_name().as_bstr(),
                a.is_tree(),
                b.raw_name().as_bstr(),
                b.is_tree(),
            )
        });
    }

    fn linear_scan_reference(
        entries: &[DecodedTreeEntry],
        prefix: &str,
    ) -> (Option<TreeEntry>, Option<String>) {
        let mut found: Option<TreeEntry> = None;
        let mut err: Option<String> = None;
        for e in entries {
            if !e.raw_name().starts_with(prefix.as_bytes())
                || !matches_ticket_filename(&e.entry.name, prefix)
            {
                continue;
            }
            if found.is_some() {
                err = Some("ambiguous committed record".to_string());
                break;
            }
            if e.entry.mode != 0o100644 && e.entry.mode != 0o100755 {
                err = Some("not a regular committed record".to_string());
                break;
            }
            found = Some(e.entry.clone());
        }
        (if err.is_some() { None } else { found }, err)
    }

    fn run_scan(entries: &[DecodedTreeEntry], prefix: &str) -> (Option<TreeEntry>, Option<String>) {
        let mut found = None;
        let mut err = None;
        scan_entries(entries, prefix, &mut found, &mut err);
        (if err.is_some() { None } else { found }, err)
    }

    #[test]
    fn scan_entries_handles_shared_file_and_directory_prefixes() {
        // Includes `foo-1` (file), `foo-1.md` (file, too short for `foo-1`),
        // `foo-1/` (directory), `foo-10.md` (file after `foo-1/`),
        // `foo/` (directory sorting AFTER `foo-*` because `'/' > '-'`), and `foo0.md`.
        let mut entries = vec![
            decoded_entry(b"foo", 0o040000, 1),
            decoded_entry(b"foo-1", 0o100644, 2),
            decoded_entry(b"foo-1.md", 0o100644, 3),
            decoded_entry(b"foo-1", 0o040000, 4),
            decoded_entry(b"foo-10.md", 0o100644, 5),
            decoded_entry(b"foo0.md", 0o100644, 6),
        ];
        sort_git_tree_order(&mut entries);

        // Verify Git tree sort order places `foo-1/` between `foo-1.md` and `foo-10.md`,
        // and places `foo/` after `foo-10.md` (because `'-' < '.' < '/' < '0'`).
        let ordered: Vec<(&str, bool)> = entries
            .iter()
            .map(|e| (e.entry.name.as_str(), e.is_tree()))
            .collect();
        assert_eq!(
            ordered,
            vec![
                ("foo-1", false),
                ("foo-1.md", false),
                ("foo-1", true),
                ("foo-10.md", false),
                ("foo", true),
                ("foo0.md", false),
            ]
        );

        // Prefix `foo-1` skips `foo-1` (no `.md`), skips `foo-1.md` (empty title),
        // crosses over `foo-1/` directory, and matches `foo-10.md`.
        let (found, err) = run_scan(&entries, "foo-1");
        assert_eq!(err, None);
        assert_eq!(found.as_ref().map(|e| e.name.as_str()), Some("foo-10.md"));

        // Prefix `foo-1 ` finds nothing even though `foo-1` file, `foo-1.md`, `foo-1/`,
        // and `foo/` surround it.
        let (found, err) = run_scan(&entries, "foo-1 ");
        assert_eq!(err, None);
        assert_eq!(found, None);

        // Prefix `foo` matches `foo-1.md`, crosses over `foo-1/` and `foo/`,
        // and detects ambiguity with `foo-10.md`.
        let (found, err) = run_scan(&entries, "foo");
        assert_eq!(found, None);
        assert_eq!(err.as_deref(), Some("ambiguous committed record"));

        // Prefix `foo0` skips `foo/` (`'/' < '0'`) and does not match `foo0.md` (empty title).
        let (found, err) = run_scan(&entries, "foo0");
        assert_eq!(err, None);
        assert_eq!(found, None);
    }

    #[test]
    fn scan_entries_reports_non_regular_matching_directory_and_symlink() {
        let mut entries = vec![
            decoded_entry(b"foo-1", 0o040000, 1),
            decoded_entry(b"foo-1 title.md", 0o040000, 2),
            decoded_entry(b"foo-2 link.md", 0o120000, 3),
            decoded_entry(b"foo-3 exec.md", 0o100755, 4),
        ];
        sort_git_tree_order(&mut entries);

        let (found, err) = run_scan(&entries, "foo-1 ");
        assert_eq!(found, None);
        assert_eq!(err.as_deref(), Some("not a regular committed record"));

        let (found, err) = run_scan(&entries, "foo-2 ");
        assert_eq!(found, None);
        assert_eq!(err.as_deref(), Some("not a regular committed record"));

        let (found, err) = run_scan(&entries, "foo-3 ");
        assert_eq!(err, None);
        assert_eq!(
            found.as_ref().map(|e| (e.name.as_str(), e.mode)),
            Some(("foo-3 exec.md", 0o100755))
        );
    }

    #[test]
    fn scan_entries_matches_linear_reference_across_diverse_entries_and_prefixes() {
        let mut entries = vec![
            decoded_entry(b"a", 0o100644, 1),
            decoded_entry(b"a", 0o040000, 2),
            decoded_entry(b"a.md", 0o100644, 3),
            decoded_entry(b"foo", 0o100644, 4),
            decoded_entry(b"foo", 0o040000, 5),
            decoded_entry(b"foo-1", 0o100644, 6),
            decoded_entry(b"foo-1", 0o040000, 7),
            decoded_entry(b"foo-1 a.md", 0o100644, 8),
            decoded_entry(b"foo-1.md", 0o100644, 9),
            decoded_entry(b"foo-10.md", 0o100755, 10),
            decoded_entry(b"foo-2 dup1.md", 0o100644, 11),
            decoded_entry(b"foo-2 dup2.md", 0o100644, 12),
            decoded_entry(b"foo-3 dir.md", 0o040000, 13),
            decoded_entry(b"foo-4 sym.md", 0o120000, 14),
            decoded_entry(b"foo0a.md", 0o100644, 15),
            decoded_entry(b"TASKS-1 \xff.md", 0o100644, 16),
            decoded_entry(b"\x80bad.md", 0o100644, 17),
            decoded_entry("é-1 title.md".as_bytes(), 0o100644, 18),
            decoded_entry(b"\xfftail.md", 0o100644, 19),
        ];
        sort_git_tree_order(&mut entries);

        let prefixes = [
            "", "0", "TASKS-1 ", "TASKS-2 ", "a", "a.", "b", "foo", "foo-", "foo-1", "foo-1 ",
            "foo-1.", "foo-10", "foo-2 ", "foo-3 ", "foo-4 ", "foo-9 ", "foo0", "foo0a", "zzz",
            "é-1 ",
        ];

        for prefix in prefixes {
            assert_eq!(
                run_scan(&entries, prefix),
                linear_scan_reference(&entries, prefix),
                "mismatch for prefix {prefix:?}"
            );
        }

        // Empty slice edge case.
        assert_eq!(run_scan(&[], "foo-1 "), (None, None));
        assert_eq!(run_scan(&[], ""), (None, None));
    }

    fn open_empty_test_repo(tmp: &tempfile::TempDir) -> OpenedRepository {
        use std::path::PathBuf;

        use crate::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};

        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir(&repo_dir).unwrap();
        crate::test_git::run_git(&repo_dir, &["init", "-b", "main"]);

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap()
    }

    fn write_test_tree(
        opened: &OpenedRepository,
        mut entries: Vec<gix::objs::tree::Entry>,
    ) -> gix::ObjectId {
        use gix::prelude::Write as ObjWrite;

        entries.sort_by(|a, b| {
            cmp_tree_entries(
                a.filename.as_bstr(),
                a.mode.is_tree(),
                b.filename.as_bstr(),
                b.mode.is_tree(),
            )
        });
        let tree = gix::objs::Tree { entries };
        let mut buf = Vec::new();
        gix::objs::WriteTo::write_to(&tree, &mut buf).unwrap();
        ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Tree, &buf).unwrap()
    }

    fn write_test_commit(
        opened: &OpenedRepository,
        tree: gix::ObjectId,
        parents: &[gix::ObjectId],
        unix_secs: i64,
        msg: &str,
    ) -> gix::ObjectId {
        let sig = gix::actor::Signature {
            name: "Tester".into(),
            email: "tester@example.invalid".into(),
            time: gix::date::Time::new(unix_secs, 0),
        };
        let commit = gix::objs::Commit {
            tree,
            parents: parents.iter().copied().collect(),
            author: sig.clone(),
            committer: sig,
            encoding: None,
            message: msg.into(),
            extra_headers: Vec::new(),
        };
        opened.repo.write_object(commit).unwrap().detach()
    }

    #[test]
    fn history_records_binary_search_end_to_end_with_git_trees() {
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let opened = open_empty_test_repo(&tmp);
        let write_tree = |entries: Vec<TreeEntryObj>| write_test_tree(&opened, entries);

        let blob_a = opened.repo.write_blob(b"a\n").unwrap().detach();
        let blob_b = opened.repo.write_blob(b"b\n").unwrap().detach();
        let dummy_sub = write_tree(vec![TreeEntryObj {
            mode: EntryKind::Blob.into(),
            filename: "nested.txt".into(),
            oid: blob_a,
        }]);

        let bucket_tree = write_tree(vec![
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "foo-9".into(),
                oid: dummy_sub,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "foo-9.md".into(),
                oid: blob_a,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "foo-9 archived.md".into(),
                oid: blob_b,
            },
        ]);
        let archive_tree = write_tree(vec![TreeEntryObj {
            mode: EntryKind::Tree.into(),
            filename: "0000".into(),
            oid: bucket_tree,
        }]);

        // Root tree exercises file/dir prefix collisions (`foo-1.md`, `foo-1/`,
        // `foo-1 title.md`, `foo-10.md`, `foo/`), directory matching `.md`, and
        // invalid UTF-8 sorting before a non-ASCII UTF-8 prefix (`é-1 `).
        let root_tree = write_tree(vec![
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "archive".into(),
                oid: archive_tree,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "foo".into(),
                oid: dummy_sub,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "foo-1.md".into(),
                oid: blob_a,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "foo-1".into(),
                oid: dummy_sub,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "foo-1 title.md".into(),
                oid: blob_a,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "foo-10.md".into(),
                oid: blob_b,
            },
            TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "foo-2 dir.md".into(),
                oid: dummy_sub,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: b"\x80invalid.md".as_slice().into(),
                oid: blob_a,
            },
            TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "é-1 utf8.md".into(),
                oid: blob_b,
            },
        ]);

        let results = history_records(
            &opened,
            root_tree,
            &[
                HistoryRecordRequest {
                    bucket: "archive/0000".into(),
                    prefix: "foo-1 ".into(),
                },
                HistoryRecordRequest {
                    bucket: "archive/0000".into(),
                    prefix: "foo-1".into(),
                },
                HistoryRecordRequest {
                    bucket: "archive/0000".into(),
                    prefix: "foo-2 ".into(),
                },
                HistoryRecordRequest {
                    bucket: "archive/0000".into(),
                    prefix: "foo-9 ".into(),
                },
                HistoryRecordRequest {
                    bucket: "archive/0000".into(),
                    prefix: "é-1 ".into(),
                },
                HistoryRecordRequest {
                    bucket: "archive/0000".into(),
                    prefix: "foo-missing ".into(),
                },
            ],
        )
        .unwrap();

        assert_eq!(
            results[0].entry.as_ref().map(|e| e.name.as_str()),
            Some("foo-1 title.md")
        );
        assert_eq!(results[0].err, None);

        // `foo-1` matches both `foo-1 title.md` (before `foo-1/`) and `foo-10.md` (after `foo-1/`).
        assert_eq!(results[1].entry, None);
        assert_eq!(
            results[1].err.as_deref(),
            Some("ambiguous committed record")
        );

        assert_eq!(results[2].entry, None);
        assert_eq!(
            results[2].err.as_deref(),
            Some("not a regular committed record")
        );

        assert_eq!(
            results[3].entry.as_ref().map(|e| e.name.as_str()),
            Some("foo-9 archived.md")
        );
        assert_eq!(results[3].err, None);

        assert_eq!(
            results[4].entry.as_ref().map(|e| e.name.as_str()),
            Some("é-1 utf8.md")
        );
        assert_eq!(results[4].err, None);

        assert_eq!(results[5].entry, None);
        assert_eq!(results[5].err, None);
    }

    #[test]
    fn commit_info_and_tree_changes_respect_git_sort_order_and_limits() {
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let opened = open_empty_test_repo(&tmp);

        let b_task1 = opened
            .repo
            .write_blob(b"Topic: alpha\n\n## Description\nbody\n")
            .unwrap()
            .detach();
        let b_foo_bar = opened
            .repo
            .write_blob(b"blob-before-dir\n")
            .unwrap()
            .detach();
        let b_nested = opened.repo.write_blob(b"nested\n").unwrap().detach();
        let b_deleted = opened.repo.write_blob(b"gone\n").unwrap().detach();
        let b_task3 = opened
            .repo
            .write_blob(b"Topic: beta\n<<<<<<< conflict\n")
            .unwrap()
            .detach();
        let foo_tree = write_test_tree(
            &opened,
            vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "nested.txt".into(),
                oid: b_nested,
            }],
        );

        let t1 = write_test_tree(
            &opened,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "TASKS-1 Initial.md".into(),
                    oid: b_task1,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "foo-bar".into(),
                    oid: b_foo_bar,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "foo".into(),
                    oid: foo_tree,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "deleted-later.txt".into(),
                    oid: b_deleted,
                },
            ],
        );
        let t2 = write_test_tree(
            &opened,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "TASKS-1 Initial.md".into(),
                    oid: b_task1,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "TASKS-3 New.md".into(),
                    oid: b_task3,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "foo-bar".into(),
                    oid: b_foo_bar,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "foo".into(),
                    oid: foo_tree,
                },
            ],
        );

        let c1 = write_test_commit(&opened, t1, &[], 1_700_000_000, "c1");
        let c_side = write_test_commit(&opened, t1, &[c1], 1_700_000_010, "side");
        let c2 = write_test_commit(&opened, t2, &[c1], 1_700_000_020, "c2");
        let c_merge = write_test_commit(&opened, t2, &[c2, c_side], 1_700_000_030, "merge");

        let info = commit_info(&opened, c_merge).unwrap();
        assert_eq!(info.parents, vec![c2, c_side]);
        assert_eq!(info.tree, t2);
        assert_eq!(info.committer_unix_secs, 1_700_000_030);

        let t1_loaded = commit_info(&opened, c1).unwrap().tree;
        let t2_loaded = commit_info(&opened, c2).unwrap().tree;
        let (changes, complete) =
            tree_changes(&opened, Some(t1_loaded), Some(t2_loaded), 0).unwrap();
        assert!(complete);
        assert_eq!(changes.len(), 2);
        let changed_names: Vec<&str> = changes
            .iter()
            .map(|c| {
                c.after
                    .as_ref()
                    .or(c.before.as_ref())
                    .unwrap()
                    .name
                    .as_str()
            })
            .collect();
        assert_eq!(changed_names, vec!["TASKS-3 New.md", "deleted-later.txt"]);

        let (limited, complete_lim) =
            tree_changes(&opened, Some(t1_loaded), Some(t2_loaded), 1).unwrap();
        assert!(!complete_lim && limited.is_empty());

        let (same, complete_same) =
            tree_changes(&opened, Some(t1_loaded), Some(t1_loaded), 1).unwrap();
        assert!(complete_same && same.is_empty());
    }

    #[test]
    fn history_paths_unsorted_walks_merges_deleted_files_depth_and_directory_filter() {
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let opened = open_empty_test_repo(&tmp);

        let b_deleted = opened.repo.write_blob(b"gone\n").unwrap().detach();
        let b_keep = opened.repo.write_blob(b"keep\n").unwrap().detach();
        let b_side = opened.repo.write_blob(b"side\n").unwrap().detach();

        let deep_tree = write_test_tree(
            &opened,
            vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "file.txt".into(),
                oid: b_side,
            }],
        );
        let side_only_tree = write_test_tree(
            &opened,
            vec![TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "deep".into(),
                oid: deep_tree,
            }],
        );

        let t1 = write_test_tree(
            &opened,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "deleted-later.txt".into(),
                    oid: b_deleted,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "keep.txt".into(),
                    oid: b_keep,
                },
            ],
        );
        let t_side = write_test_tree(
            &opened,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "deleted-later.txt".into(),
                    oid: b_deleted,
                },
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "keep.txt".into(),
                    oid: b_keep,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "side-only".into(),
                    oid: side_only_tree,
                },
            ],
        );
        let t2 = write_test_tree(
            &opened,
            vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "keep.txt".into(),
                oid: b_keep,
            }],
        );
        let t_merge = write_test_tree(
            &opened,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "keep.txt".into(),
                    oid: b_keep,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "side-only".into(),
                    oid: side_only_tree,
                },
            ],
        );

        let c1 = write_test_commit(&opened, t1, &[], 1_700_000_000, "c1");
        let c_side = write_test_commit(&opened, t_side, &[c1], 1_700_000_010, "side");
        let c2 = write_test_commit(&opened, t2, &[c1], 1_700_000_020, "c2");
        let c_merge = write_test_commit(&opened, t_merge, &[c2, c_side], 1_700_000_030, "merge");

        let all_paths = history_paths_unsorted(&opened, &[c_merge], "", 10).unwrap();
        assert!(all_paths.contains(&"deleted-later.txt".to_string()));
        assert!(all_paths.contains(&"side-only/deep/file.txt".to_string()));

        let shallow_paths = history_paths_unsorted(&opened, &[c_merge], "", 0).unwrap();
        assert!(shallow_paths.contains(&"deleted-later.txt".to_string()));
        assert!(!shallow_paths.contains(&"side-only/deep/file.txt".to_string()));

        let dir_filtered = history_paths_unsorted(&opened, &[c_merge], "side-only", 5).unwrap();
        assert_eq!(dir_filtered, vec!["side-only/deep/file.txt".to_string()]);
    }

    #[test]
    fn history_record_and_tree_ticket_entries_resolve_root_and_archive_bucket() {
        use gix::objs::tree::Entry as TreeEntryObj;

        let tmp = tempfile::TempDir::new().unwrap();
        let opened = open_empty_test_repo(&tmp);

        let b_task1 = opened
            .repo
            .write_blob(b"Topic: alpha\n\n## Description\nbody\n")
            .unwrap()
            .detach();
        let b_task2 = opened
            .repo
            .write_blob(b"# TASKS-2\n\n## Description\nok\n")
            .unwrap()
            .detach();
        let bucket_tree = write_test_tree(
            &opened,
            vec![TreeEntryObj {
                mode: EntryKind::Blob.into(),
                filename: "TASKS-2 Archived.md".into(),
                oid: b_task2,
            }],
        );
        let archive_tree = write_test_tree(
            &opened,
            vec![TreeEntryObj {
                mode: EntryKind::Tree.into(),
                filename: "0000".into(),
                oid: bucket_tree,
            }],
        );
        let root_tree = write_test_tree(
            &opened,
            vec![
                TreeEntryObj {
                    mode: EntryKind::Blob.into(),
                    filename: "TASKS-1 Initial.md".into(),
                    oid: b_task1,
                },
                TreeEntryObj {
                    mode: EntryKind::Tree.into(),
                    filename: "archive".into(),
                    oid: archive_tree,
                },
            ],
        );
        let commit = write_test_commit(&opened, root_tree, &[], 1_700_000_000, "seed");

        let r1 = history_record(&opened, root_tree, "archive/0000", "TASKS-1 ")
            .unwrap()
            .unwrap();
        assert_eq!(r1.name, "TASKS-1 Initial.md");
        let r2 = history_record(&opened, root_tree, "archive/0000", "TASKS-2 ")
            .unwrap()
            .unwrap();
        assert_eq!(r2.name, "TASKS-2 Archived.md");

        let batch = history_records(
            &opened,
            root_tree,
            &[
                HistoryRecordRequest {
                    bucket: "archive/0000".into(),
                    prefix: "TASKS-1 ".into(),
                },
                HistoryRecordRequest {
                    bucket: "archive/0000".into(),
                    prefix: "TASKS-999 ".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(batch[0].entry.as_ref().unwrap().name, "TASKS-1 Initial.md");
        assert!(batch[1].entry.is_none() && batch[1].err.is_none());

        let ticket_entries =
            tree_ticket_entries(&opened, commit, "archive/0000", "TASKS-2 ").unwrap();
        assert_eq!(ticket_entries[0].name, "archive/0000/TASKS-2 Archived.md");
        assert_eq!(
            crate::inspect::tree_at(&opened, commit, Some("archive/0000"))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn scan_topic_blobs_handles_preamble_truncation_conflicts_invalid_utf8_and_missing_oid() {
        let tmp = tempfile::TempDir::new().unwrap();
        let opened = open_empty_test_repo(&tmp);

        let clean_no_topic = opened
            .repo
            .write_blob(b"# Clean\n\n## Description\nhi\n")
            .unwrap()
            .detach();
        let clean_topic = opened
            .repo
            .write_blob(b"Topic: alpha\n\n## Description\nbody\n")
            .unwrap()
            .detach();
        let conflict_topic = opened
            .repo
            .write_blob(b"Topic: beta\n<<<<<<< conflict\n")
            .unwrap()
            .detach();
        let bad_utf8_id = opened.repo.write_blob([0xFF, 0xFE, b'x']).unwrap().detach();
        let missing_id =
            gix::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap();

        let scan = scan_topic_blobs(
            &opened,
            &[
                clean_no_topic,
                clean_topic,
                conflict_topic,
                bad_utf8_id,
                missing_id,
            ],
        );
        assert_eq!(scan.failed_index, Some(4));
        assert_eq!(scan.matches.len(), 3);

        // Clean Topic header retains only the preamble up to "\n## ".
        assert_eq!(scan.matches[0].index, 1);
        assert_eq!(scan.matches[0].flags, TOPIC_BLOB_TOPIC_HEADER);
        assert_eq!(scan.matches[0].data, b"Topic: alpha\n");

        // Topic + conflict marker retains the full blob.
        assert_eq!(scan.matches[1].index, 2);
        assert_eq!(
            scan.matches[1].flags,
            TOPIC_BLOB_TOPIC_HEADER | TOPIC_BLOB_CONFLICT_MARKER
        );
        assert!(scan.matches[1].data.windows(7).any(|w| w == b"<<<<<<<"));

        // Invalid UTF-8 blob is flagged.
        assert_eq!(scan.matches[2].index, 3);
        assert_eq!(scan.matches[2].flags, TOPIC_BLOB_INVALID_UTF8);
    }
}
