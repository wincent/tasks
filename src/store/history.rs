use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use crate::history::{
    CommitInfo, HistoryRecordRequest, TreeChange, TreeEntry, commit_info, history_record,
    history_records, tree_changes,
};

use super::{
    ARCHIVE_DIR, TaskStore, archive_bucket, format_id, parse_ticket_base, valid_archive_bucket,
};

const HISTORY_DELTA_LIMIT: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskUpdate {
    pub commit: gix::ObjectId,
    pub unix_secs: i64,
}

#[derive(Debug, Clone, Default)]
struct RecordChange {
    prior: Option<TreeEntry>,
    replaces: bool,
    duplicate: bool,
}

#[derive(Debug, Clone, Default)]
struct HistoryDelta {
    changes: HashMap<usize, RecordChange>,
    fallback: bool,
}

#[derive(Debug, Clone)]
enum HeadIndexSlot {
    Unique(TreeEntry),
    Duplicate,
}

#[derive(Debug, Clone)]
struct FrontierNode {
    rev: gix::ObjectId,
    info: CommitInfo,
    seq: usize,
}

impl PartialEq for FrontierNode {
    fn eq(&self, other: &Self) -> bool {
        self.info.committer_unix_secs == other.info.committer_unix_secs && self.seq == other.seq
    }
}

impl Eq for FrontierNode {}

impl PartialOrd for FrontierNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FrontierNode {
    fn cmp(&self, other: &Self) -> Ordering {
        // Max-heap by committer timestamp descending, tie-broken by smaller seq first.
        self.info
            .committer_unix_secs
            .cmp(&other.info.committer_unix_secs)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// Resolves last committed edits against one committed snapshot of `refs/heads/tasks`.
/// Keyed by ticket number across root and canonical archive bucket (ignoring
/// archive/unarchive moves and mode-only changes) and following matching
/// `(basename, blob_oid)` across merge-commit parents.
pub struct TaskHistory<'a> {
    store: &'a TaskStore<'a>,
    head: gix::ObjectId,
    commits: HashMap<gix::ObjectId, CommitInfo>,
    trees: HashMap<gix::ObjectId, gix::ObjectId>,
    deltas: HashMap<(gix::ObjectId, gix::ObjectId), HistoryDelta>,
    resolved: HashMap<usize, TaskUpdate>,
    head_index: Option<HashMap<String, HashMap<usize, HeadIndexSlot>>>,
}

impl<'a> TaskHistory<'a> {
    pub fn new(store: &'a TaskStore<'a>, head: gix::ObjectId) -> Self {
        Self {
            store,
            head,
            commits: HashMap::new(),
            trees: HashMap::new(),
            deltas: HashMap::new(),
            resolved: HashMap::new(),
            head_index: None,
        }
    }

    fn wrap_error(&self, number: usize, err: impl std::fmt::Display) -> String {
        format!(
            "{}: updated history unavailable: {err}",
            format_id(&self.store.config.prefix, number)
        )
    }

    fn commit_info(&mut self, revision: gix::ObjectId) -> Result<CommitInfo, String> {
        if let Some(info) = self.commits.get(&revision) {
            return Ok(info.clone());
        }
        let info = commit_info(self.store.opened, revision)?;
        self.trees.insert(revision, info.tree);
        self.commits.insert(revision, info.clone());
        Ok(info)
    }

    fn root_tree(&mut self, revision: gix::ObjectId) -> Result<gix::ObjectId, String> {
        if let Some(&tree) = self.trees.get(&revision) {
            return Ok(tree);
        }
        if let Ok(info) = self.commit_info(revision) {
            return Ok(info.tree);
        }
        let tree = self
            .store
            .opened
            .repo
            .find_commit(revision)
            .map_err(|e| format!("read commit {revision}: {e}"))?
            .tree_id()
            .map_err(|e| format!("read commit tree {revision}: {e}"))?
            .detach();
        self.trees.insert(revision, tree);
        Ok(tree)
    }

    fn ticket_number(&self, name: &str) -> Option<usize> {
        let (prefix, number, _) = parse_ticket_base(name)?;
        if prefix != self.store.config.prefix {
            return None;
        }
        Some(number)
    }

    /// Resolve the last committed edit for a single ticket number, reusing cached results.
    pub fn last_update(&mut self, number: usize) -> Result<TaskUpdate, String> {
        if let Some(&update) = self.resolved.get(&number) {
            return Ok(update);
        }
        let update = self
            .last_update_inner(number)
            .map_err(|e| self.wrap_error(number, e))?;
        self.resolved.insert(number, update);
        Ok(update)
    }

    fn last_update_inner(&mut self, number: usize) -> Result<TaskUpdate, String> {
        let mut revision = self.head;
        let Some(mut current) = self.record(revision, number)? else {
            return Err("no committed task record".to_string());
        };
        loop {
            let info = self.commit_info(revision)?;
            let mut same: Option<(gix::ObjectId, TreeEntry)> = None;
            for &parent in &info.parents {
                let prior = self.parent_record((revision, parent), number, &current)?;
                // An archive move or mode change is not a record edit. At a
                // merge, follow the first parent that already had the record;
                // if none did, the merge introduced this version.
                if let Some(p) = prior {
                    if current.name == p.name && current.id == p.id {
                        same = Some((parent, p));
                        break;
                    }
                }
            }
            match same {
                Some((parent, prior)) => {
                    revision = parent;
                    current = prior;
                }
                None => {
                    return Ok(TaskUpdate {
                        commit: revision,
                        unix_secs: info.committer_unix_secs,
                    });
                }
            }
        }
    }

    /// Resolve the last committed edit for all requested ticket numbers in a
    /// single backwards frontier walk from `self.head`.
    pub fn last_updates(
        &mut self,
        numbers: &[usize],
    ) -> Result<HashMap<usize, TaskUpdate>, String> {
        let mut results = HashMap::with_capacity(numbers.len());
        if numbers.is_empty() {
            return Ok(results);
        }
        let mut order: HashMap<usize, usize> = HashMap::with_capacity(numbers.len());
        let mut pending = Vec::new();
        for (i, &number) in numbers.iter().enumerate() {
            if order.contains_key(&number) {
                continue;
            }
            order.insert(number, i);
            if let Some(&update) = self.resolved.get(&number) {
                results.insert(number, update);
                continue;
            }
            pending.push(number);
        }
        if pending.is_empty() {
            return Ok(results);
        }

        let mut head_active: HashMap<usize, TreeEntry> = HashMap::with_capacity(pending.len());
        for &number in &pending {
            let entry = self
                .record(self.head, number)
                .map_err(|e| self.wrap_error(number, e))?;
            let Some(entry) = entry else {
                return Err(self.wrap_error(number, "no committed task record"));
            };
            head_active.insert(number, entry);
        }

        let mut frontier: HashMap<gix::ObjectId, HashMap<usize, TreeEntry>> = HashMap::new();
        let mut queue: BinaryHeap<FrontierNode> = BinaryHeap::new();
        let mut seq = 0usize;

        self.push_frontier(
            self.head,
            head_active,
            &order,
            &mut frontier,
            &mut queue,
            &mut seq,
        )?;

        while let Some(node) = queue.pop() {
            let Some(active) = frontier.remove(&node.rev) else {
                continue;
            };
            if active.is_empty() {
                continue;
            }
            if node.info.parents.is_empty() {
                let update = TaskUpdate {
                    commit: node.rev,
                    unix_secs: node.info.committer_unix_secs,
                };
                for number in active.into_keys() {
                    results.insert(number, update);
                    self.resolved.insert(number, update);
                }
                continue;
            }

            let mut remaining = active;
            for &parent in &node.info.parents {
                if remaining.is_empty() {
                    break;
                }
                let edge = (node.rev, parent);
                if !self.deltas.contains_key(&edge) {
                    let delta = self.read_delta(edge);
                    self.deltas.insert(edge, delta);
                }
                let is_fallback = self.deltas[&edge].fallback;

                let next_remaining = if !is_fallback {
                    // Clone the small list of changed ticket numbers intersecting `remaining`
                    // so we can borrow `self` mutably only if a fallback `record()` lookup is needed.
                    let touched: Vec<(usize, RecordChange)> = {
                        let delta = &self.deltas[&edge];
                        delta
                            .changes
                            .iter()
                            .filter(|(n, _)| remaining.contains_key(n))
                            .map(|(&n, ch)| (n, ch.clone()))
                            .collect()
                    };
                    let mut first_err: Option<(usize, usize, String)> = None;
                    let mut next_rem: HashMap<usize, TreeEntry> = HashMap::new();
                    for (number, change) in touched {
                        let Some(current) = remaining.get(&number).cloned() else {
                            continue;
                        };
                        let prior_res = if change.duplicate
                            || change
                                .prior
                                .as_ref()
                                .is_some_and(|p| !change.replaces || !regular_record(p))
                        {
                            self.record(parent, number)
                        } else if change.replaces {
                            Ok(change.prior)
                        } else {
                            Ok(Some(current.clone()))
                        };
                        match prior_res {
                            Err(e) => {
                                let idx = order.get(&number).copied().unwrap_or(usize::MAX);
                                if first_err.as_ref().is_none_or(|(best, _, _)| idx < *best) {
                                    first_err = Some((idx, number, e));
                                }
                                remaining.remove(&number);
                            }
                            Ok(Some(prior))
                                if current.name == prior.name && current.id == prior.id =>
                            {
                                remaining.insert(number, prior);
                            }
                            Ok(_) => {
                                remaining.remove(&number);
                                next_rem.insert(number, current);
                            }
                        }
                    }
                    if let Some((_, num, err)) = first_err {
                        return Err(self.wrap_error(num, err));
                    }
                    next_rem
                } else {
                    self.fallback_parent_batch(parent, &mut remaining, &order)?
                };

                if !remaining.is_empty() {
                    self.push_frontier(
                        parent,
                        remaining,
                        &order,
                        &mut frontier,
                        &mut queue,
                        &mut seq,
                    )?;
                }
                remaining = next_remaining;
            }

            if !remaining.is_empty() {
                let update = TaskUpdate {
                    commit: node.rev,
                    unix_secs: node.info.committer_unix_secs,
                };
                for number in remaining.into_keys() {
                    results.insert(number, update);
                    self.resolved.insert(number, update);
                }
            }
        }

        Ok(results)
    }

    fn push_frontier(
        &mut self,
        rev: gix::ObjectId,
        mut group: HashMap<usize, TreeEntry>,
        order: &HashMap<usize, usize>,
        frontier: &mut HashMap<gix::ObjectId, HashMap<usize, TreeEntry>>,
        queue: &mut BinaryHeap<FrontierNode>,
        seq: &mut usize,
    ) -> Result<(), String> {
        if let Some(existing) = frontier.get_mut(&rev) {
            if group.len() > existing.len() {
                std::mem::swap(existing, &mut group);
            }
            for (n, e) in group {
                existing.insert(n, e);
            }
            return Ok(());
        }
        let info = self
            .commit_info(rev)
            .map_err(|e| self.wrap_error(first_number(&group, order), e))?;
        frontier.insert(rev, group);
        *seq += 1;
        queue.push(FrontierNode {
            rev,
            info,
            seq: *seq,
        });
        Ok(())
    }

    fn fallback_parent_batch(
        &mut self,
        parent: gix::ObjectId,
        remaining: &mut HashMap<usize, TreeEntry>,
        order: &HashMap<usize, usize>,
    ) -> Result<HashMap<usize, TreeEntry>, String> {
        if remaining.len() == 1 {
            let (&number, current) = remaining.iter().next().unwrap();
            let current = current.clone();
            let prior = self
                .record(parent, number)
                .map_err(|e| self.wrap_error(number, e))?;
            if let Some(p) = prior {
                if current.name == p.name && current.id == p.id {
                    remaining.insert(number, p);
                    return Ok(HashMap::new());
                }
            }
            remaining.remove(&number);
            let mut next = HashMap::with_capacity(1);
            next.insert(number, current);
            return Ok(next);
        }

        let root = self
            .root_tree(parent)
            .map_err(|e| self.wrap_error(first_number(remaining, order), e))?;
        let mut nums = Vec::with_capacity(remaining.len());
        let mut reqs = Vec::with_capacity(remaining.len());
        for &number in remaining.keys() {
            nums.push(number);
            reqs.push(HistoryRecordRequest {
                bucket: archive_bucket(number),
                prefix: format!("{} ", format_id(&self.store.config.prefix, number)),
            });
        }
        let recs = history_records(self.store.opened, root, &reqs).map_err(|e| {
            self.wrap_error(first_number(remaining, order), format!("at {parent}: {e}"))
        })?;

        let mut first_err: Option<(usize, usize, String)> = None;
        let mut next_remaining = HashMap::new();
        for (i, number) in nums.into_iter().enumerate() {
            let rec = &recs[i];
            if let Some(ref e) = rec.err {
                let idx = order.get(&number).copied().unwrap_or(usize::MAX);
                if first_err.as_ref().is_none_or(|(best, _, _)| idx < *best) {
                    first_err = Some((idx, number, e.clone()));
                }
                continue;
            }
            let current = remaining[&number].clone();
            if let Some(ref prior) = rec.entry {
                if current.name == prior.name && current.id == prior.id {
                    remaining.insert(number, prior.clone());
                    continue;
                }
            }
            remaining.remove(&number);
            next_remaining.insert(number, current);
        }
        if let Some((_, num, err)) = first_err {
            return Err(self.wrap_error(num, format!("at {parent}: {err}")));
        }
        Ok(next_remaining)
    }

    fn parent_record(
        &mut self,
        edge: (gix::ObjectId, gix::ObjectId),
        number: usize,
        current: &TreeEntry,
    ) -> Result<Option<TreeEntry>, String> {
        if !self.deltas.contains_key(&edge) {
            let delta = self.read_delta(edge);
            self.deltas.insert(edge, delta);
        }
        let delta = &self.deltas[&edge];
        if delta.fallback {
            return self.record(edge.1, number);
        }
        let Some(change) = delta.changes.get(&number).cloned() else {
            return Ok(Some(current.clone()));
        };
        if change.duplicate
            || change
                .prior
                .as_ref()
                .is_some_and(|p| !change.replaces || !regular_record(p))
        {
            return self.record(edge.1, number);
        }
        if change.replaces {
            return Ok(change.prior);
        }
        Ok(Some(current.clone()))
    }

    fn read_delta(&mut self, edge: (gix::ObjectId, gix::ObjectId)) -> HistoryDelta {
        let fallback = HistoryDelta {
            changes: HashMap::new(),
            fallback: true,
        };
        let Ok(before) = self.root_tree(edge.1) else {
            return fallback;
        };
        let Ok(after) = self.root_tree(edge.0) else {
            return fallback;
        };
        let mut remaining = HISTORY_DELTA_LIMIT;
        let compare = |before: Option<gix::ObjectId>,
                       after: Option<gix::ObjectId>,
                       rem: &mut usize|
         -> Option<Vec<TreeChange>> {
            if before == after {
                return Some(Vec::new());
            }
            if *rem == 0 {
                return None;
            }
            match tree_changes(self.store.opened, before, after, *rem) {
                Ok((changes, true)) => {
                    *rem = rem.saturating_sub(changes.len());
                    Some(changes)
                }
                _ => None,
            }
        };

        let Some(root_changes) = compare(Some(before), Some(after), &mut remaining) else {
            return fallback;
        };

        let mut delta = HistoryDelta::default();
        let mut add = |entry: Option<&TreeEntry>, dir: &str, prior: bool| {
            let Some(entry) = entry else {
                return;
            };
            let Some(number) = self.ticket_number(&entry.name) else {
                return;
            };
            if !dir.is_empty() && dir != archive_bucket(number) {
                return;
            }
            let ch = delta.changes.entry(number).or_default();
            if prior {
                ch.duplicate = ch.prior.is_some();
                ch.prior = Some(entry.clone());
            } else {
                ch.replaces = true;
            }
        };

        let mut old_archive: Option<TreeEntry> = None;
        let mut new_archive: Option<TreeEntry> = None;
        for change in &root_changes {
            add(change.before.as_ref(), "", true);
            add(change.after.as_ref(), "", false);
            if change
                .before
                .as_ref()
                .is_some_and(|e| e.name == ARCHIVE_DIR)
            {
                old_archive = change.before.clone();
            }
            if change.after.as_ref().is_some_and(|e| e.name == ARCHIVE_DIR) {
                new_archive = change.after.clone();
            }
        }
        if !directory_or_absent(old_archive.as_ref()) || !directory_or_absent(new_archive.as_ref())
        {
            return fallback;
        }
        let Some(buckets) = compare(
            old_archive.as_ref().map(|e| e.id),
            new_archive.as_ref().map(|e| e.id),
            &mut remaining,
        ) else {
            return fallback;
        };
        for bucket in &buckets {
            let name = bucket
                .before
                .as_ref()
                .or(bucket.after.as_ref())
                .map(|e| e.name.as_str())
                .unwrap_or("");
            let dir = format!("{ARCHIVE_DIR}/{name}");
            if !valid_archive_bucket(&dir) {
                continue;
            }
            if !directory_or_absent(bucket.before.as_ref())
                || !directory_or_absent(bucket.after.as_ref())
            {
                return fallback;
            }
            let Some(entries) = compare(
                bucket.before.as_ref().map(|e| e.id),
                bucket.after.as_ref().map(|e| e.id),
                &mut remaining,
            ) else {
                return fallback;
            };
            for change in &entries {
                add(change.before.as_ref(), &dir, true);
                add(change.after.as_ref(), &dir, false);
            }
        }
        delta
    }

    fn record(
        &mut self,
        revision: gix::ObjectId,
        number: usize,
    ) -> Result<Option<TreeEntry>, String> {
        if revision != self.head {
            let root = self.root_tree(revision)?;
            let prefix = format!("{} ", format_id(&self.store.config.prefix, number));
            let bucket = archive_bucket(number);
            return history_record(self.store.opened, root, &bucket, &prefix)
                .map_err(|e| format!("at {revision}: {e}"));
        }
        if self.head_index.is_none() {
            self.head_index = Some(HashMap::new());
        }
        let mut found: Option<TreeEntry> = None;
        let dirs = [String::new(), archive_bucket(number)];
        for dir in dirs {
            let needs_load = !self.head_index.as_ref().unwrap().contains_key(&dir);
            if needs_load {
                let entries = self.store.entries(&dir, Some(revision))?;
                let mut idx: HashMap<usize, HeadIndexSlot> = HashMap::new();
                for entry in entries {
                    let Some(tree) = entry.tree else {
                        continue;
                    };
                    let Some(n) = self.ticket_number(&tree.name) else {
                        continue;
                    };
                    use std::collections::hash_map::Entry;
                    match idx.entry(n) {
                        Entry::Occupied(mut e) => {
                            e.insert(HeadIndexSlot::Duplicate);
                        }
                        Entry::Vacant(e) => {
                            e.insert(HeadIndexSlot::Unique(tree));
                        }
                    }
                }
                self.head_index.as_mut().unwrap().insert(dir.clone(), idx);
            }
            if let Some(slot) = self.head_index.as_ref().unwrap()[&dir].get(&number) {
                match slot {
                    HeadIndexSlot::Duplicate => {
                        return Err(format!("ambiguous committed record at {revision}"));
                    }
                    HeadIndexSlot::Unique(entry) => {
                        if found.is_some() {
                            return Err(format!("ambiguous committed record at {revision}"));
                        }
                        if !regular_record(entry) {
                            return Err(format!("not a regular committed record at {revision}"));
                        }
                        found = Some(entry.clone());
                    }
                }
            }
        }
        Ok(found)
    }
}

fn first_number(group: &HashMap<usize, TreeEntry>, order: &HashMap<usize, usize>) -> usize {
    let mut best_num = 0usize;
    let mut best_idx = usize::MAX;
    for &n in group.keys() {
        let idx = order.get(&n).copied().unwrap_or(usize::MAX);
        if idx < best_idx {
            best_idx = idx;
            best_num = n;
        }
    }
    best_num
}

fn directory_or_absent(entry: Option<&TreeEntry>) -> bool {
    entry.is_none_or(|e| e.mode == 0o040000)
}

fn regular_record(entry: &TreeEntry) -> bool {
    entry.mode == 0o100644 || entry.mode == 0o100755
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
    use crate::transactions::SignatureEnv;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use tempfile::TempDir;

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_SYSTEM")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn git_stdin(dir: &Path, args: &[&str], input: &[u8]) -> String {
        let mut child = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_SYSTEM")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git");
        child.stdin.as_mut().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn hash_blob(repo: &Path, content: &str) -> String {
        git_stdin(repo, &["hash-object", "-w", "--stdin"], content.as_bytes())
    }

    fn mktree(repo: &Path, entries: &[(&str, &str, &str, &str)]) -> String {
        let mut buf = String::new();
        for (mode, kind, oid, name) in entries {
            buf.push_str(&format!("{mode} {kind} {oid}\t{name}\n"));
        }
        git_stdin(repo, &["mktree"], buf.as_bytes())
    }

    fn commit_tree(repo: &Path, tree: &str, parents: &[&str], ts: i64, msg: &str) -> gix::ObjectId {
        let mut args = vec!["commit-tree", tree];
        for p in parents {
            args.push("-p");
            args.push(p);
        }
        args.push("-m");
        args.push(msg);
        let ts_str = format!("{ts} +0000");
        let out = Command::new("git")
            .current_dir(repo)
            .args(&args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_SYSTEM")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_AUTHOR_DATE", &ts_str)
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_DATE", &ts_str)
            .output()
            .expect("commit-tree");
        assert!(
            out.status.success(),
            "commit-tree failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let hex = String::from_utf8(out.stdout).unwrap().trim().to_owned();
        gix::ObjectId::from_hex(hex.as_bytes()).unwrap()
    }

    fn clean_env(home: &Path) -> DiscoveryEnv {
        DiscoveryEnv {
            home: Some(home.to_path_buf()),
            xdg_config_home: Some(home.join(".config")),
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        }
    }

    fn init_store_repo(tmp: &TempDir) -> (PathBuf, PathBuf, String) {
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hi\n").unwrap();
        run_git(&repo, &["add", "README.md"]);
        run_git(&repo, &["commit", "-m", "init"]);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let sig_env = SignatureEnv {
            author_name: Some("Test".into()),
            author_email: Some("test@example.com".into()),
            author_date: Some("1700000000 +0000".into()),
            committer_name: Some("Test".into()),
            committer_email: Some("test@example.com".into()),
            committer_date: Some("1700000000 +0000".into()),
            fallback_unix_secs: 1_700_000_000,
        };
        TaskStore::init(&opened, &env, "TASKS", None, &sig_env, false).unwrap();
        let cfg_blob = hash_blob(&repo, "prefix: TASKS\n");
        (repo, home, cfg_blob)
    }

    fn set_tasks_ref(repo: &Path, oid: gix::ObjectId) {
        run_git(repo, &["update-ref", "refs/heads/tasks", &oid.to_string()]);
    }

    #[test]
    fn first_number_and_frontier_node_ordering_and_equality() {
        let dummy = TreeEntry {
            mode: 0o100644,
            id: gix::ObjectId::empty_tree(gix::hash::Kind::Sha1),
            name: "TASKS-1 a.md".into(),
            invalid_utf8: false,
        };
        let empty: HashMap<usize, TreeEntry> = HashMap::new();
        let order: HashMap<usize, usize> = [(30, 0), (10, 1), (20, 2)].into_iter().collect();
        assert_eq!(first_number(&empty, &order), 0);

        let mut group = HashMap::new();
        group.insert(20, dummy.clone());
        group.insert(99, dummy.clone()); // absent from order -> usize::MAX
        group.insert(10, dummy.clone());
        assert_eq!(first_number(&group, &order), 10);

        group.insert(30, dummy);
        assert_eq!(first_number(&group, &order), 30);

        let info_a = CommitInfo {
            tree: gix::ObjectId::empty_tree(gix::hash::Kind::Sha1),
            parents: Vec::new(),
            committer_unix_secs: 1_700_000_100,
        };
        let n1 = FrontierNode {
            rev: info_a.tree,
            info: info_a.clone(),
            seq: 1,
        };
        let n1_dup = n1.clone();
        let n2 = FrontierNode {
            rev: info_a.tree,
            info: info_a,
            seq: 2,
        };
        assert_eq!(n1, n1_dup);
        assert_ne!(n1, n2);
        // Tie-break on equal timestamp: smaller seq compares greater (popped first from max-heap).
        assert_eq!(n1.cmp(&n2), Ordering::Greater);
        assert_eq!(n2.cmp(&n1), Ordering::Less);
    }

    #[test]
    fn last_update_handles_archive_move_mode_change_merges_and_cache() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg) = init_store_repo(&tmp);

        let b1_v1 = hash_blob(&repo, "# TASKS-1: First\n\nStatus: open\n");
        let b1_v2 = hash_blob(&repo, "# TASKS-1: First\n\nStatus: done\n");
        let b2_v1 = hash_blob(&repo, "# TASKS-2: Second\n\nStatus: open\n");
        let b3_v1 = hash_blob(&repo, "# TASKS-3: Side\n\nStatus: open\n");
        let b4_v1 = hash_blob(&repo, "# TASKS-4: Merge edit\n\nStatus: open\n");
        let b4_v2 = hash_blob(&repo, "# TASKS-4: Merge edit\n\nStatus: done\n");
        let other_prefix = hash_blob(&repo, "# OTHER-1: Ignored\n\nStatus: open\n");

        // C1: TASKS-1 (v1), TASKS-2 (v1), TASKS-4 (v1), plus unrelated prefix file.
        let t1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b1_v1, "TASKS-1 First.md"),
                ("100644", "blob", &b2_v1, "TASKS-2 Second.md"),
                ("100644", "blob", &b4_v1, "TASKS-4 Merge edit.md"),
                ("100644", "blob", &other_prefix, "OTHER-1 Ignored.md"),
            ],
        );
        let c1 = commit_tree(&repo, &t1, &[], 1_700_000_010, "c1");

        // C2 (on main): archive TASKS-1 (move to canonical bucket, unchanged blob) + mode-only change on TASKS-2.
        let b1_dir = archive_bucket(1);
        let b1_name = b1_dir.strip_prefix("archive/").unwrap();
        let bucket = mktree(&repo, &[("100644", "blob", &b1_v1, "TASKS-1 First.md")]);
        let archive = mktree(&repo, &[("040000", "tree", &bucket, b1_name)]);
        let t2 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("040000", "tree", &archive, "archive"),
                ("100755", "blob", &b2_v1, "TASKS-2 Second.md"),
                ("100644", "blob", &b4_v1, "TASKS-4 Merge edit.md"),
                ("100644", "blob", &other_prefix, "OTHER-1 Ignored.md"),
            ],
        );
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_000_020, "c2");

        // C3 (side branch from C1): introduces TASKS-3 and edits TASKS-1 to v2.
        let t3 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b1_v2, "TASKS-1 First.md"),
                ("100644", "blob", &b2_v1, "TASKS-2 Second.md"),
                ("100644", "blob", &b3_v1, "TASKS-3 Side.md"),
                ("100644", "blob", &b4_v1, "TASKS-4 Merge edit.md"),
            ],
        );
        let c3 = commit_tree(&repo, &t3, &[&c1.to_string()], 1_700_000_030, "c3");

        // M (merge of C2 and C3): keeps TASKS-1 v2 in archive, TASKS-2 unchanged, TASKS-3 from C3,
        // and edits TASKS-4 to v2 in the merge commit itself.
        let m_bucket = mktree(&repo, &[("100644", "blob", &b1_v2, "TASKS-1 First.md")]);
        let m_archive = mktree(&repo, &[("040000", "tree", &m_bucket, b1_name)]);
        let tm = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("040000", "tree", &m_archive, "archive"),
                ("100755", "blob", &b2_v1, "TASKS-2 Second.md"),
                ("100644", "blob", &b3_v1, "TASKS-3 Side.md"),
                ("100644", "blob", &b4_v2, "TASKS-4 Merge edit.md"),
            ],
        );
        let cm = commit_tree(
            &repo,
            &tm,
            &[&c2.to_string(), &c3.to_string()],
            1_700_000_040,
            "merge",
        );
        set_tasks_ref(&repo, cm);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        let mut hist = TaskHistory::new(&store, cm);

        // Single-task last_update exercises last_update_inner + parent_record.
        assert_eq!(
            hist.last_update(1).unwrap(),
            TaskUpdate {
                commit: c3,
                unix_secs: 1_700_000_030
            }
        );
        // Second call hits cache.
        assert_eq!(hist.last_update(1).unwrap().commit, c3);

        // Mode-only change at C2 is ignored; resolves back to C1.
        assert_eq!(
            hist.last_update(2).unwrap(),
            TaskUpdate {
                commit: c1,
                unix_secs: 1_700_000_010
            }
        );
        // Side-branch ticket follows second parent to C3.
        assert_eq!(
            hist.last_update(3).unwrap(),
            TaskUpdate {
                commit: c3,
                unix_secs: 1_700_000_030
            }
        );
        // Ticket edited in merge commit resolves to merge commit M.
        assert_eq!(
            hist.last_update(4).unwrap(),
            TaskUpdate {
                commit: cm,
                unix_secs: 1_700_000_040
            }
        );
        // Missing ticket fails with wrapped error.
        let err = hist.last_update(999).unwrap_err();
        assert!(
            err.contains("TASKS-999: updated history unavailable: no committed task record"),
            "{err}"
        );

        // last_updates handles empty input, duplicates, and all-cached pending.
        assert!(hist.last_updates(&[]).unwrap().is_empty());
        let cached = hist.last_updates(&[1, 1, 2]).unwrap();
        assert_eq!(cached[&1].commit, c3);
        assert_eq!(cached[&2].commit, c1);
    }

    #[test]
    fn fallback_parent_batch_and_delta_fallback_paths() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg) = init_store_repo(&tmp);

        // C1: 135 tasks (exceeds HISTORY_DELTA_LIMIT = 128 when all change or are added at once).
        let base_blob = hash_blob(&repo, "# v1\n");
        let edit_blob = hash_blob(&repo, "# v2\n");
        let mut c1_names: Vec<(String, String)> = Vec::new();
        for n in 1..=135 {
            c1_names.push((format!("TASKS-{n} Task {n}.md"), base_blob.clone()));
        }
        let mut c1_entries: Vec<(&str, &str, &str, &str)> =
            vec![("100644", "blob", &cfg, ".tasks.yml")];
        for (name, oid) in &c1_names {
            c1_entries.push(("100644", "blob", oid, name));
        }
        let t1 = mktree(&repo, &c1_entries);
        let c1 = commit_tree(&repo, &t1, &[], 1_700_001_000, "c1");

        // C2: modifies tasks 1..=132 (>128 changes -> delta.fallback = true), leaves 133..=135 unchanged,
        // and adds 136.
        let mut c2_names: Vec<(String, String)> = Vec::new();
        for n in 1..=132 {
            c2_names.push((format!("TASKS-{n} Task {n}.md"), edit_blob.clone()));
        }
        for n in 133..=135 {
            c2_names.push((format!("TASKS-{n} Task {n}.md"), base_blob.clone()));
        }
        c2_names.push(("TASKS-136 Task 136.md".to_string(), edit_blob.clone()));
        let mut c2_entries: Vec<(&str, &str, &str, &str)> =
            vec![("100644", "blob", &cfg, ".tasks.yml")];
        for (name, oid) in &c2_names {
            c2_entries.push(("100644", "blob", oid, name));
        }
        let t2 = mktree(&repo, &c2_entries);
        let c2 = commit_tree(&repo, &t2, &[&c1.to_string()], 1_700_002_000, "c2");
        set_tasks_ref(&repo, c2);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();

        // 1. Batch fallback with remaining.len() == 1 (both matching prior and modified in child).
        let mut h1 = TaskHistory::new(&store, c2);
        let single_unchanged = h1.last_updates(&[133]).unwrap();
        assert_eq!(single_unchanged[&133].commit, c1);
        let single_changed = h1.last_updates(&[1]).unwrap();
        assert_eq!(single_changed[&1].commit, c2);

        // 2. Batch fallback with remaining.len() > 1 (mix of unchanged, modified, and new).
        let mut h2 = TaskHistory::new(&store, c2);
        let batch = h2.last_updates(&[133, 134, 2, 136]).unwrap();
        assert_eq!(batch[&133].commit, c1);
        assert_eq!(batch[&134].commit, c1);
        assert_eq!(batch[&2].commit, c2);
        assert_eq!(batch[&136].commit, c2);

        // 3. Single-task last_update across a fallback edge exercises parent_record's delta.fallback branch.
        let mut h3 = TaskHistory::new(&store, c2);
        assert_eq!(h3.last_update(135).unwrap().commit, c1);
        assert_eq!(h3.last_update(136).unwrap().commit, c2);
    }

    #[test]
    fn frontier_convergence_and_non_directory_archive_and_errors() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg) = init_store_repo(&tmp);

        let b1 = hash_blob(&repo, "# t1\n");
        let b2 = hash_blob(&repo, "# t2\n");
        let b3 = hash_blob(&repo, "# t3\n");
        let b4 = hash_blob(&repo, "# t4\n");
        let b_alt = hash_blob(&repo, "# alt\n");

        // Diamond DAG with equal-timestamp branches converging on C0 so push_frontier
        // merges two groups onto C0 (exercising swap + FrontierNode equal-timestamp cmp).
        let t0 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b1, "TASKS-1 One.md"),
                ("100644", "blob", &b2, "TASKS-2 Two.md"),
                ("100644", "blob", &b3, "TASKS-3 Three.md"),
                ("100644", "blob", &b4, "TASKS-4 Four.md"),
            ],
        );
        let c0 = commit_tree(&repo, &t0, &[], 1_700_000_100, "c0");

        // Branch A (ts=200): modifies TASKS-2, TASKS-3, TASKS-4; leaves TASKS-1 unchanged.
        let ta = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b1, "TASKS-1 One.md"),
                ("100644", "blob", &b_alt, "TASKS-2 Two.md"),
                ("100644", "blob", &b_alt, "TASKS-3 Three.md"),
                ("100644", "blob", &b_alt, "TASKS-4 Four.md"),
            ],
        );
        let ca = commit_tree(&repo, &ta, &[&c0.to_string()], 1_700_000_200, "ca");

        // Branch B (ts=200, same timestamp!): leaves TASKS-2, TASKS-3, TASKS-4 unchanged; modifies TASKS-1.
        let tb = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b_alt, "TASKS-1 One.md"),
                ("100644", "blob", &b2, "TASKS-2 Two.md"),
                ("100644", "blob", &b3, "TASKS-3 Three.md"),
                ("100644", "blob", &b4, "TASKS-4 Four.md"),
            ],
        );
        let cb = commit_tree(&repo, &tb, &[&c0.to_string()], 1_700_000_200, "cb");

        // Merge M (parents ca, cb): keeps TASKS-1 from ca (b1), TASKS-2/3/4 from cb (b2/b3/b4).
        // Thus ca passes {1} to c0, then cb passes {2,3,4} to c0 (group.len() > existing.len() -> swap!).
        let cm = commit_tree(
            &repo,
            &t0,
            &[&ca.to_string(), &cb.to_string()],
            1_700_000_300,
            "cm",
        );
        set_tasks_ref(&repo, cm);

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();
        let mut hist = TaskHistory::new(&store, cm);
        let res = hist.last_updates(&[1, 2, 3, 4]).unwrap();
        for n in 1..=4 {
            assert_eq!(res[&n].commit, c0, "task {n} should trace back to c0");
        }

        // Now test non-directory `archive`, invalid archive bucket, misplaced ticket in wrong bucket,
        // and non-directory bucket blob in read_delta.
        let b1_dir = archive_bucket(1);
        let b1_name = b1_dir.strip_prefix("archive/").unwrap();
        let other_dir = archive_bucket(10_000);
        let other_name = other_dir.strip_prefix("archive/").unwrap();

        let bad_archive_blob = hash_blob(&repo, "not a dir\n");
        let t_blob_arch = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &bad_archive_blob, "archive"),
                ("100644", "blob", &b1, "TASKS-1 One.md"),
            ],
        );
        let c_ba1 = commit_tree(&repo, &t_blob_arch, &[], 1_700_001_000, "blob-arch-1");
        let wrong_bucket = mktree(&repo, &[("100644", "blob", &b1, "TASKS-1 One.md")]);
        let bad_bucket_tree = mktree(
            &repo,
            &[
                ("040000", "tree", &wrong_bucket, "not-a-bucket"),
                ("040000", "tree", &wrong_bucket, other_name),
                ("100644", "blob", &bad_archive_blob, b1_name),
            ],
        );
        let t_bad_buckets = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("040000", "tree", &bad_bucket_tree, "archive"),
                ("100644", "blob", &b1, "TASKS-1 One.md"),
            ],
        );
        let c_ba2 = commit_tree(
            &repo,
            &t_bad_buckets,
            &[&c_ba1.to_string()],
            1_700_001_100,
            "bad-buckets",
        );
        let t_clean = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b1, "TASKS-1 One.md"),
            ],
        );
        let c_ba3 = commit_tree(
            &repo,
            &t_clean,
            &[&c_ba2.to_string()],
            1_700_001_200,
            "clean-after-bad-buckets",
        );
        set_tasks_ref(&repo, c_ba3);
        // Non-directory bucket in parent triggers read_delta fallback and fails closed on history_record.
        let mut h_arch = TaskHistory::new(&store, c_ba3);
        let err = h_arch.last_update(1).unwrap_err();
        assert!(
            err.contains("expected a directory in the committed tree"),
            "{err}"
        );

        // Non-directory `archive` entry in parent also triggers read_delta fallback and fails closed.
        let c_ba_direct = commit_tree(
            &repo,
            &t_clean,
            &[&c_ba1.to_string()],
            1_700_001_250,
            "clean-after-blob-archive",
        );
        let mut h_blob_arch = TaskHistory::new(&store, c_ba_direct);
        let err = h_blob_arch.last_update(1).unwrap_err();
        assert!(err.contains("archive directory is obstructed"), "{err}");

        // Test read_delta ignoring misplaced bucket entry and invalid bucket dir without fallback.
        let t_misplaced = mktree(
            &repo,
            &[
                ("040000", "tree", &wrong_bucket, "not-a-bucket"),
                ("040000", "tree", &wrong_bucket, other_name),
            ],
        );
        let t_m1 = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("040000", "tree", &t_misplaced, "archive"),
                ("100644", "blob", &b1, "TASKS-1 One.md"),
            ],
        );
        let c_m1 = commit_tree(&repo, &t_m1, &[], 1_700_002_000, "m1");
        let c_m2 = commit_tree(&repo, &t_clean, &[&c_m1.to_string()], 1_700_002_100, "m2");
        let mut h_mis = TaskHistory::new(&store, c_m2);
        assert_eq!(h_mis.last_updates(&[1]).unwrap()[&1].commit, c_m1);
    }

    #[test]
    fn ambiguous_and_non_regular_records_report_errors_in_order() {
        let tmp = TempDir::new().unwrap();
        let (repo, home, cfg) = init_store_repo(&tmp);
        let b1 = hash_blob(&repo, "# t1\n");
        let b2 = hash_blob(&repo, "# t2\n");
        let b1_dir = archive_bucket(1);
        let b1_name = b1_dir.strip_prefix("archive/").unwrap();

        let env = clean_env(&home);
        let opened = open_fail_closed(&repo, &env, &OpenHooks::default()).unwrap();
        let store = TaskStore::open(&opened, &env).unwrap();

        // 1. Duplicate record in root at HEAD.
        let t_dup_root = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b1, "TASKS-1 A.md"),
                ("100644", "blob", &b2, "TASKS-1 B.md"),
            ],
        );
        let c_dup_root = commit_tree(&repo, &t_dup_root, &[], 1_700_000_010, "dup-root");
        let mut h = TaskHistory::new(&store, c_dup_root);
        let err = h.last_update(1).unwrap_err();
        assert!(err.contains("ambiguous committed record"), "{err}");

        // 2. Duplicate record across root and canonical archive bucket at HEAD.
        let buck = mktree(&repo, &[("100644", "blob", &b1, "TASKS-1 A.md")]);
        let arch = mktree(&repo, &[("040000", "tree", &buck, b1_name)]);
        let t_dup_cross = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("040000", "tree", &arch, "archive"),
                ("100644", "blob", &b1, "TASKS-1 A.md"),
            ],
        );
        let c_dup_cross = commit_tree(&repo, &t_dup_cross, &[], 1_700_000_020, "dup-cross");
        let mut h = TaskHistory::new(&store, c_dup_cross);
        let err = h.last_updates(&[1]).unwrap_err();
        assert!(err.contains("ambiguous committed record"), "{err}");

        // 3. Non-regular (symlink mode 120000) record at HEAD.
        let t_sym = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("120000", "blob", &b1, "TASKS-1 Sym.md"),
            ],
        );
        let c_sym = commit_tree(&repo, &t_sym, &[], 1_700_000_030, "sym-head");
        let mut h = TaskHistory::new(&store, c_sym);
        let err = h.last_update(1).unwrap_err();
        assert!(err.contains("not a regular committed record"), "{err}");

        // 4. Duplicate/non-regular record in parent triggers fast-path fallback to self.record(parent)
        //    and orders errors by caller's requested slice order (both fast path and fallback_parent_batch).
        let t_parent_bad = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b1, "TASKS-1 A.md"),
                ("100644", "blob", &b2, "TASKS-1 B.md"),
                ("120000", "blob", &b1, "TASKS-2 Sym.md"),
            ],
        );
        let c_pbad = commit_tree(&repo, &t_parent_bad, &[], 1_700_000_040, "parent-bad");
        let t_child_ok = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b1, "TASKS-1 A.md"),
                ("100644", "blob", &b1, "TASKS-2 Sym.md"),
            ],
        );
        let c_cok = commit_tree(
            &repo,
            &t_child_ok,
            &[&c_pbad.to_string()],
            1_700_000_050,
            "child-ok",
        );

        // Fast path (delta.changes has duplicate for 1 and non-regular prior for 2).
        let mut h = TaskHistory::new(&store, c_cok);
        let err = h.last_updates(&[2, 1]).unwrap_err();
        assert!(err.starts_with("TASKS-2:"), "expected TASKS-2 first: {err}");
        let mut h = TaskHistory::new(&store, c_cok);
        let err = h.last_update(1).unwrap_err();
        assert!(err.starts_with("TASKS-1:"), "{err}");
        let mut h = TaskHistory::new(&store, c_cok);
        let err = h.last_update(2).unwrap_err();
        assert!(err.starts_with("TASKS-2:"), "{err}");

        // Fallback batch path (non-dir archive forces fallback_parent_batch with 2 failing records).
        let t_child_fallback = mktree(
            &repo,
            &[
                ("100644", "blob", &cfg, ".tasks.yml"),
                ("100644", "blob", &b1, "archive"),
                ("100644", "blob", &b1, "TASKS-1 A.md"),
                ("100644", "blob", &b1, "TASKS-2 Sym.md"),
            ],
        );
        let c_cfallback = commit_tree(
            &repo,
            &t_child_fallback,
            &[&c_pbad.to_string()],
            1_700_000_060,
            "child-fallback",
        );
        let mut h = TaskHistory::new(&store, c_cfallback);
        let err = h.last_updates(&[2, 1]).unwrap_err();
        assert!(err.starts_with("TASKS-2:"), "expected TASKS-2 first: {err}");

        // Missing ticket in last_updates returns wrapped error.
        let mut h = TaskHistory::new(&store, c_cok);
        let err = h.last_updates(&[404]).unwrap_err();
        assert!(err.contains("TASKS-404:"), "{err}");

        // Bogus commit OID exercises root_tree error + read_delta fallback.
        let bogus = gix::ObjectId::from_hex(b"deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").unwrap();
        let mut h = TaskHistory::new(&store, bogus);
        assert!(h.root_tree(bogus).is_err());
        assert!(h.read_delta((bogus, c_cok)).fallback);
        assert!(h.read_delta((c_cok, bogus)).fallback);
    }
}
