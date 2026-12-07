use std::collections::{HashMap, HashSet, VecDeque};

use gix::bstr::{BStr, BString, ByteSlice};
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

/// Batch version of `history_record`, caching decoded bucket trees across requests.
pub fn history_records(
    opened: &OpenedRepository,
    root_tree_id: gix::ObjectId,
    requests: &[HistoryRecordRequest],
) -> Result<Vec<HistoryRecordResult>, String> {
    let root_entries = decode_tree_entries(opened, root_tree_id)?;
    let mut bucket_cache: HashMap<String, Result<Option<Vec<TreeEntry>>, String>> = HashMap::new();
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

        fn scan_entries(
            entries: &[TreeEntry],
            prefix: &str,
            found: &mut Option<TreeEntry>,
            err: &mut Option<String>,
        ) {
            for e in entries {
                if !matches_ticket_filename(&e.name, prefix) {
                    continue;
                }
                if found.is_some() {
                    *err = Some("ambiguous committed record".to_string());
                    return;
                }
                if e.mode != 0o100644 && e.mode != 0o100755 {
                    *err = Some("not a regular committed record".to_string());
                    return;
                }
                *found = Some(e.clone());
            }
        }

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
) -> Result<Vec<TreeEntry>, String> {
    let raw = load_raw_tree(opened, tree_id)?;
    let mut entries = Vec::new();
    for e in TreeRefIter::from_bytes(&raw, opened.repo.object_hash()) {
        let e = e.map_err(|err| format!("parse tree: {err}"))?;
        entries.push(raw_to_entry(e));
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
) -> Result<Option<Vec<TreeEntry>>, String> {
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

/// Helper to read a raw blob by OID.
pub fn read_blob(opened: &OpenedRepository, id: gix::ObjectId) -> Result<Vec<u8>, String> {
    let blob = opened
        .repo
        .find_blob(id)
        .map_err(|e| format!("read blob {id}: {e}"))?;
    Ok(blob.detach().data)
}

/// Suppress unused import warnings if `BString` isn't needed directly.
#[allow(dead_code)]
fn _keep_bstring(_: &BString) {}
