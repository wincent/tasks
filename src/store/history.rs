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
