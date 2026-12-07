use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;

use gix::bstr::ByteSlice;
use gix::index::entry::Flags as IndexFlags;

use crate::discovery::{OpenHooks, open_fail_closed};
use crate::history::{TOPIC_BLOB_INVALID_UTF8, TOPIC_BLOB_TOPIC_HEADER, scan_topic_blobs};
use crate::inspect::{
    STATUS_CONFLICTED, STATUS_INDEX_DELETED, STATUS_WT_DELETED, status_and_index_audit,
};
use crate::safe_fs::{SafeFsError, open_regular_file};
use crate::transactions::validate_index_format_file;

use super::scan::metadata_parents;
use super::{
    ARCHIVE_DIR, Task, TaskStore, format_id, in_ticket_location, parse_ticket_base, parse_topic,
    parse_topic_header,
};

fn parse_ticket_topic_path(name: &str) -> Option<String> {
    let base = name.rsplit('/').next().unwrap_or(name);
    let (prefix, number, _) = parse_ticket_base(base)?;
    if !in_ticket_location(name, number) {
        return None;
    }
    Some(format_id(&prefix, number))
}

/// Validate that a destination branch name is not in the reserved `task/`
/// namespace (case-insensitively), matching Go `destination.validate`.
pub fn validate_destination_name(topic: &str) -> Result<(), String> {
    if topic.to_ascii_lowercase().starts_with("task/") {
        return Err(format!(
            "topic {topic:?} is in the reserved task/ branch namespace"
        ));
    }
    Ok(())
}

/// Resolve the destination branch for `task`, validating both `default_target`
/// and any `Topic:` header against the reserved `task/` namespace.
pub fn resolve_task_destination(task: &Task, default_target: &str) -> Result<String, String> {
    validate_destination_name(default_target)?;
    let dest = match parse_topic(&task.content)? {
        Some(topic) => topic,
        None => default_target.to_owned(),
    };
    validate_destination_name(&dest).map_err(|e| format!("{}: {e}", task.id()))?;
    Ok(dest)
}

impl<'a> TaskStore<'a> {
    /// Fast ODB scan of all committed `Topic:` values across active + archived
    /// tickets at `self.head_id`, failing closed on invalid archive bucket
    /// directories, non-regular ticket entries, invalid UTF-8, or malformed topics.
    pub fn committed_topics(&self) -> Result<HashMap<String, String>, String> {
        self.committed_topics_at(self.head_id)
    }

    /// Fast ODB scan of all committed `Topic:` values across active + archived
    /// tickets (including legacy prefixes) at `revision`.
    pub fn committed_topics_at(
        &self,
        revision: gix::ObjectId,
    ) -> Result<HashMap<String, String>, String> {
        let mut all_entries = self.entries("", Some(revision))?;
        let (archived, arch_failures) = self.archive_entries(Some(revision));
        if !arch_failures.is_empty() {
            return Err(arch_failures.join("\n"));
        }
        all_entries.extend(archived);

        let mut candidates: Vec<(String, String, gix::ObjectId)> = Vec::new();
        let mut non_regular_name: Option<String> = None;
        for entry in all_entries {
            let Some(id) = parse_ticket_topic_path(&entry.name) else {
                continue;
            };
            let Some(ref tree) = entry.tree else {
                continue;
            };
            if tree.mode != 0o100644 && tree.mode != 0o100755 {
                non_regular_name = Some(entry.name);
                break;
            }
            candidates.push((entry.name, id, tree.id));
        }

        let oids: Vec<gix::ObjectId> = candidates.iter().map(|c| c.2).collect();
        let mut topics: HashMap<String, String> = HashMap::new();
        if !oids.is_empty() {
            let scan = scan_topic_blobs(self.opened, &oids);
            for m in scan.matches {
                let (ref name, ref id, _) = candidates[m.index];
                if m.flags & TOPIC_BLOB_INVALID_UTF8 != 0 {
                    return Err(format!("read topic in {name}: task must be UTF-8"));
                }
                let text = std::str::from_utf8(&m.data)
                    .map_err(|_| format!("read topic in {name}: task must be UTF-8"))?;
                let topic = if m.flags == TOPIC_BLOB_TOPIC_HEADER {
                    parse_topic_header(text)
                } else {
                    parse_topic(text)
                }
                .map_err(|e| format!("read topic in {name}: {e}"))?;
                if let Some(t) = topic {
                    match topics.get(&t) {
                        Some(existing) if existing.as_str() <= id.as_str() => {}
                        _ => {
                            topics.insert(t, id.clone());
                        }
                    }
                }
            }
            if let Some(err) = scan.failed_err {
                if let Some(idx) = scan.failed_index {
                    if let Some((name, _, _)) = candidates.get(idx) {
                        return Err(format!("read topic in {name}: {err}"));
                    }
                }
                return Err(err);
            }
        }
        if let Some(name) = non_regular_name {
            return Err(format!("read topic in {name}: task must be a regular file"));
        }
        Ok(topics)
    }

    /// Read recorded `Topic:` values from dirty, untracked, ignored, or
    /// index-flagged ticket files in the checked-out `tasks/` working tree
    /// without re-reading clean committed tickets (matching Go `Store.WorkingTopics`).
    pub fn working_topics(&self) -> Result<HashMap<String, String>, String> {
        if !self.checked_out {
            return Ok(HashMap::new());
        }
        let rd = fs::read_dir(&self.worktree_path)
            .map_err(|e| format!("read tasks worktree {}: {e}", self.worktree_path.display()))?;
        let mut scope_paths: Vec<String> = Vec::new();
        for item in rd {
            let item = item.map_err(|e| {
                format!("read tasks worktree {}: {e}", self.worktree_path.display())
            })?;
            let Some(name) = item.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name == ARCHIVE_DIR || parse_ticket_topic_path(&name).is_some() {
                scope_paths.push(name);
            }
        }

        let wt = open_fail_closed(&self.worktree_path, self.env, &OpenHooks::default())
            .map_err(|e| format!("open tasks worktree {}: {e}", self.worktree_path.display()))?;
        let scope_refs: Vec<&str> = scope_paths.iter().map(String::as_str).collect();
        let (changes, _) = status_and_index_audit(&wt, true, Some(&scope_refs))?;

        validate_index_format_file(&wt.repo.index_path(), wt.repo.object_hash())?;
        let index = wt
            .repo
            .open_index()
            .map_err(|e| format!("open tasks index: {e}"))?;

        struct WorkingCandidate {
            id: String,
            allow_missing: bool,
        }
        let mut candidates: BTreeMap<String, WorkingCandidate> = BTreeMap::new();
        for change in changes {
            let Some(id) = parse_ticket_topic_path(&change.path) else {
                continue;
            };
            let allow_missing = (change.status
                & (STATUS_WT_DELETED | STATUS_INDEX_DELETED | STATUS_CONFLICTED))
                != 0;
            candidates
                .entry(change.path)
                .and_modify(|c| c.allow_missing = c.allow_missing || allow_missing)
                .or_insert(WorkingCandidate { id, allow_missing });
        }
        for entry in index.entries() {
            let flagged = entry.flags.intersects(
                IndexFlags::ASSUME_VALID | IndexFlags::SKIP_WORKTREE | IndexFlags::INTENT_TO_ADD,
            ) || entry.stage() != gix::index::entry::Stage::Unconflicted;
            if !flagged {
                continue;
            }
            let path = entry.path(&index).to_str_lossy().into_owned();
            let Some(id) = parse_ticket_topic_path(&path) else {
                continue;
            };
            let allow_missing = entry
                .flags
                .intersects(IndexFlags::SKIP_WORKTREE | IndexFlags::ASSUME_VALID)
                || entry.stage() != gix::index::entry::Stage::Unconflicted;
            candidates
                .entry(path)
                .and_modify(|c| c.allow_missing = c.allow_missing || allow_missing)
                .or_insert(WorkingCandidate { id, allow_missing });
        }

        if candidates.is_empty() {
            return Ok(HashMap::new());
        }

        let mut topics: HashMap<String, String> = HashMap::new();
        let mut checked_dirs: HashSet<String> = HashSet::new();
        for (name, candidate) in candidates {
            if let Some((dir, _)) = name.rsplit_once('/') {
                if !dir.is_empty() && checked_dirs.insert(dir.to_owned()) {
                    metadata_parents(&self.worktree_path, dir, ARCHIVE_DIR)?;
                }
            }
            let full = self.worktree_path.join(&name);
            let mut file = match open_regular_file(&full, true) {
                Ok((f, _)) => f,
                Err(SafeFsError::NotFound) => {
                    if candidate.allow_missing {
                        continue;
                    }
                    return Err(format!(
                        "read topic in {name}: task disappeared while reading"
                    ));
                }
                Err(SafeFsError::NotRegularFile) => {
                    return Err(format!("read topic in {name}: task must be a regular file"));
                }
                Err(SafeFsError::TooLarge(limit)) => {
                    return Err(format!(
                        "read topic in {name}: file exceeds maximum size of {limit} bytes"
                    ));
                }
                Err(SafeFsError::Io(e)) => {
                    return Err(format!("read topic in {name}: {e}"));
                }
            };
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|e| format!("read topic in {name}: {e}"))?;
            let text = std::str::from_utf8(&buf)
                .map_err(|_| format!("read topic in {name}: task must be UTF-8"))?;
            let topic = parse_topic(text).map_err(|e| format!("read topic in {name}: {e}"))?;
            if let Some(t) = topic {
                match topics.get(&t) {
                    Some(existing) if existing.as_str() <= candidate.id.as_str() => {}
                    _ => {
                        topics.insert(t, candidate.id);
                    }
                }
            }
        }
        Ok(topics)
    }

    /// Check both committed and working-tree recorded `Topic:` values so local
    /// edits cannot hide a destination already recorded in shared history and
    /// uncommitted local tickets also protect their target branch.
    pub fn recorded_topics(&self) -> Result<HashMap<String, String>, String> {
        let mut topics = self.committed_topics_at(self.head_id)?;
        for (topic, id) in self.working_topics()? {
            match topics.get(&topic) {
                Some(existing) if existing.as_str() <= id.as_str() => {}
                _ => {
                    topics.insert(topic, id);
                }
            }
        }
        Ok(topics)
    }
}
