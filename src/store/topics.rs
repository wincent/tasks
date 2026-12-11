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
    ARCHIVE_DIR, DEFAULT_TASK_BRANCH_PREFIX, RepoConfig, Task, TaskStore, format_id,
    in_ticket_location, parse_number, parse_ticket_base, parse_topic, parse_topic_header,
};

fn parse_ticket_topic_path(name: &str) -> Option<String> {
    let base = name.rsplit('/').next().unwrap_or(name);
    let (prefix, number, _) = parse_ticket_base(base)?;
    if !in_ticket_location(name, number) {
        return None;
    }
    Some(format_id(&prefix, number))
}

/// Validate that a destination branch name does not collide or create a Git
/// directory/file conflict with task branches under `task_branch_prefix`
/// (checked case-insensitively).
///
/// When `task_branch_prefix` is the default `task/`, the entire `task/`
/// namespace (and `task` itself) is reserved. When a custom prefix is
/// configured, a narrow reservation applies so sibling topic branches under
/// the same prefix remain usable.
pub fn validate_destination_name(
    topic: &str,
    prefix: &str,
    task_branch_prefix: &str,
) -> Result<(), String> {
    let topic_lower = topic.to_lowercase();
    let tbp_lower = task_branch_prefix.to_lowercase();

    if tbp_lower == DEFAULT_TASK_BRANCH_PREFIX {
        if topic_lower.starts_with(DEFAULT_TASK_BRANCH_PREFIX) {
            return Err(format!(
                "topic {topic:?} is in the reserved task/ branch namespace"
            ));
        }
        if tbp_lower.starts_with(&format!("{topic_lower}/")) {
            return Err(format!(
                "topic {topic:?} conflicts with the reserved task/ branch namespace"
            ));
        }
        return Ok(());
    }

    if tbp_lower.starts_with(&format!("{topic_lower}/")) {
        return Err(format!(
            "topic {topic:?} conflicts with configured task_branch_prefix {task_branch_prefix:?}"
        ));
    }

    let id_prefix = format!("{tbp_lower}{}-", prefix.to_ascii_lowercase());
    if let Some(rest) = topic_lower.strip_prefix(&id_prefix) {
        let number_part = rest.split(['-', '/']).next().unwrap_or("");
        if let Ok((None, _)) = parse_number(number_part) {
            return Err(format!(
                "topic {topic:?} conflicts with reserved task branch pattern under {task_branch_prefix:?}"
            ));
        }
    }

    Ok(())
}

/// Resolve the destination branch for `task`, validating both
/// `default_target_branch` and any `Topic:` header against `config`.
pub fn resolve_task_destination(task: &Task, config: &RepoConfig) -> Result<String, String> {
    validate_destination_name(
        &config.default_target_branch,
        &config.prefix,
        &config.task_branch_prefix,
    )?;
    let dest = match parse_topic(&task.content)? {
        Some(topic) => topic,
        None => config.default_target_branch.clone(),
    };
    validate_destination_name(&dest, &config.prefix, &config.task_branch_prefix)
        .map_err(|e| format!("{}: {e}", task.id()))?;
    Ok(dest)
}

impl<'a> TaskStore<'a> {
    /// Fast ODB scan of all committed `Topic:` values across active + archived
    /// tickets (including legacy prefixes) at `revision`, failing closed on
    /// invalid archive bucket directories, non-regular ticket entries, invalid
    /// UTF-8, or malformed topics.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_destination_name_default_task_prefix_reserves_entire_namespace() {
        for prefix_variant in [DEFAULT_TASK_BRANCH_PREFIX, "TASK/", "Task/"] {
            for rejected in ["task/demo-1", "TASK/anything", "Task/Mixed", "task", "TASK"] {
                let err = validate_destination_name(rejected, "DEMO", prefix_variant).unwrap_err();
                assert!(
                    err.contains("reserved task/"),
                    "expected reserved task/ error for {rejected:?} under {prefix_variant:?}, got: {err:?}"
                );
            }
        }
        for allowed in ["main", "task-feature", "greg-hurrell/my-feature", "tasks-1"] {
            validate_destination_name(allowed, "DEMO", DEFAULT_TASK_BRANCH_PREFIX)
                .unwrap_or_else(|e| panic!("expected {allowed:?} to be allowed, got: {e}"));
        }
    }

    #[test]
    fn validate_destination_name_custom_slash_prefix_uses_narrow_reservation() {
        for allowed in [
            "greg-hurrell/my-feature",
            "Greg-Hurrell/my-feature",
            "greg-hurrell/other-1",
            "greg-hurrell/demo-01",
            "greg-hurrell/demo-0",
            "greg-hurrell/demo-1a",
            "greg-hurrell/demo-1a/sub",
            "greg-hurrell/demo-notes",
            "greg-hurrell/demo-",
            "task/demo-1",
            "task",
            "main",
        ] {
            validate_destination_name(allowed, "DEMO", "Greg-Hurrell/")
                .unwrap_or_else(|e| panic!("expected {allowed:?} to be allowed, got: {e}"));
        }

        for rejected in [
            "greg-hurrell",
            "Greg-Hurrell",
            "greg-hurrell/demo-1",
            "GREG-HURRELL/DEMO-1",
            "greg-hurrell/demo-1-3765155700",
            "greg-hurrell/demo-1-anything",
            "greg-hurrell/demo-1-123/sub",
            "greg-hurrell/demo-1/sub",
            "GREG-HURRELL/DEMO-1/sub",
        ] {
            assert!(
                validate_destination_name(rejected, "DEMO", "Greg-Hurrell/").is_err(),
                "expected {rejected:?} to be rejected"
            );
        }

        // Multi-segment slash prefix.
        for rejected in ["a", "A", "a/b", "a/B", "a/b/demo-2", "a/b/demo-2/sub"] {
            assert!(
                validate_destination_name(rejected, "DEMO", "a/b/").is_err(),
                "expected {rejected:?} to be rejected for a/b/"
            );
        }
        for allowed in ["a/c", "a/b/my-feature", "a/b/other-2"] {
            validate_destination_name(allowed, "DEMO", "a/b/").unwrap_or_else(|e| {
                panic!("expected {allowed:?} to be allowed for a/b/, got: {e}")
            });
        }
    }

    #[test]
    fn validate_destination_name_custom_hyphen_prefix_uses_narrow_reservation() {
        for allowed in [
            "greg-hurrell",
            "greg-hurrell/my-feature",
            "greg-hurrell-my-feature",
            "greg-hurrell-other-1",
            "greg-hurrell-demo-01",
            "greg-hurrell-demo-1a",
            "task/demo-1",
        ] {
            validate_destination_name(allowed, "DEMO", "greg-hurrell-")
                .unwrap_or_else(|e| panic!("expected {allowed:?} to be allowed, got: {e}"));
        }

        for rejected in [
            "greg-hurrell-demo-1",
            "GREG-HURRELL-DEMO-1",
            "greg-hurrell-demo-1-3765155700",
            "greg-hurrell-demo-1/sub",
            "GREG-HURRELL-DEMO-1/sub",
        ] {
            assert!(
                validate_destination_name(rejected, "DEMO", "greg-hurrell-").is_err(),
                "expected {rejected:?} to be rejected"
            );
        }

        // Multi-segment hyphen prefix rejects ancestor `a`, allows sibling `a/b`.
        assert!(validate_destination_name("a", "DEMO", "a/b-").is_err());
        assert!(validate_destination_name("A", "DEMO", "a/b-").is_err());
        validate_destination_name("a/b", "DEMO", "a/b-").unwrap();
        validate_destination_name("a/b-feature", "DEMO", "a/b-").unwrap();
        assert!(validate_destination_name("a/b-demo-5", "DEMO", "a/b-").is_err());
        assert!(validate_destination_name("a/b-demo-5/sub", "DEMO", "a/b-").is_err());
    }

    #[test]
    fn validate_destination_name_unicode_case_folding() {
        for (prefix, rejected_topics, allowed_topics) in [
            (
                "ÉÉÉ/",
                &[
                    "ééé",
                    "Ééé",
                    "ééé/demo-1",
                    "Ééé/DEMO-1",
                    "ééé/demo-1-3765155700",
                    "ééé/demo-1/sub",
                ][..],
                &[
                    "ééé/my-feature",
                    "ÉÉÉ/my-feature",
                    "ééé/other-1",
                    "ééé/demo-01",
                ][..],
            ),
            (
                "ééé/",
                &["ÉÉÉ", "ÉÉÉ/demo-1", "Ééé/DEMO-1/sub"][..],
                &["ÉÉÉ/my-feature", "ÉÉÉ/other-1"][..],
            ),
            (
                "Ü/É/",
                &["ü", "ü/é", "ü/é/demo-2", "Ü/é/DEMO-2/sub"][..],
                &["ü/other", "ü/é/my-feature"][..],
            ),
            (
                "ÉÉÉ-",
                &[
                    "ééé-demo-1",
                    "Ééé-DEMO-1",
                    "ééé-demo-1-3765155700",
                    "ééé-demo-1/sub",
                ][..],
                &["ééé", "ééé/my-feature", "ééé-my-feature", "ééé-other-1"][..],
            ),
            (
                "Ü/É-",
                &["ü", "ü/é-demo-5", "ü/é-DEMO-5/sub"][..],
                &["ü/é", "ü/é-feature"][..],
            ),
        ] {
            for rejected in rejected_topics {
                assert!(
                    validate_destination_name(rejected, "DEMO", prefix).is_err(),
                    "expected {rejected:?} to be rejected under {prefix:?}"
                );
            }
            for allowed in allowed_topics {
                validate_destination_name(allowed, "DEMO", prefix).unwrap_or_else(|e| {
                    panic!("expected {allowed:?} to be allowed under {prefix:?}, got: {e}")
                });
            }
        }
    }

    #[test]
    fn resolve_task_destination_uses_repo_config_prefix_and_task_branch_prefix() {
        let cfg = RepoConfig {
            prefix: "DEMO".to_string(),
            default_target_branch: "main".to_string(),
            task_branch_prefix: "greg-hurrell/".to_string(),
        };
        let make_task = |topic_line: &str| Task {
            number: 1,
            title: "Example".to_string(),
            status: "open".to_string(),
            path: "DEMO-1 Example.md".to_string(),
            archived: false,
            content: format!("# DEMO-1: Example\n\nStatus: open\n{topic_line}\n## Description\n"),
            activity: Vec::new(),
        };

        assert_eq!(
            resolve_task_destination(&make_task(""), &cfg).unwrap(),
            "main"
        );
        assert_eq!(
            resolve_task_destination(&make_task("Topic: greg-hurrell/my-feature\n"), &cfg).unwrap(),
            "greg-hurrell/my-feature"
        );
        let err =
            resolve_task_destination(&make_task("Topic: greg-hurrell/demo-1\n"), &cfg).unwrap_err();
        assert!(err.starts_with("DEMO-1: "), "got: {err}");
    }
}
