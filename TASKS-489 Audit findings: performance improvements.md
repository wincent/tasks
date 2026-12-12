# TASKS-489: Audit findings: performance improvements

Status: closed

## Description

- **Audited commit**: `a24f3875050a469e990deae3eb9207b385c4f8e5`
- **Standing invariants**: `docs/adrs/0006-periodic-technical-debt-sweeps.md`, `docs/adrs/0013-rust-and-gitoxide-port.md`, `docs/adrs/0014-unsafe-rust-posture.md`, `docs/adrs/0005-minimize-dependency-footprint.md`
- **Overall posture**: Existing hot-path optimizations (`TaskHistory::last_updates` frontier walk + `tree_changes` deltas, `BatchTicketReader`, `IndexPreflight`, `scan_topic_blobs`, `CleanupPass` caches, `tail::scan_history_window`, `LockProbeCache`) are sound. Three verified, actionable issues clear the ADR-0006/0013/0014 cost-benefit bar: 1 high-impact O(N^2) pathspec cliff, 1 medium-impact O(history) number-allocation scan with unnecessary `storage/` traversal, and 1 low-impact pure negative-complexity simplification.

---

## Actionable Findings

### High / Warning

#### 1. O(N^2) literal pathspec matching in `status_and_index_audit` on listing and cleanup paths
- **Location**: `src/inspect.rs:850-1181` (specifically `src/inspect.rs:1047-1057`), called by `print_task_listing` (`src/cli/mod.rs:695-697`) and `TaskStore::working_topics` (`src/store/topics.rs:176-194`)
- **Rationale**: `status_and_index_audit` converts every entry in `literal_paths` into a separate `:(literal)<path>` pattern passed to `gix::status::Platform::into_iter(patterns)`. Both `print_task_listing` (used by `tasks list`, `tasks search`, and `tasks archive --query`) and `TaskStore::working_topics` (used by `tasks cleanup` and post-merge auto-removal) pass up to N individual ticket paths. Inside `gix-status` (tree-index diff, index-worktree diff, and dirwalk), `gix-pathspec::Search` linearly scans all N patterns for every candidate entry M >= N, yielding O(N * M) = O(N^2) work (plus N `fstatat` calls on regular files in `check_readable_path_directories`). Empirical measurements with `./target/release/tasks` on checked-out `tasks/` confirmed quadratic scaling: (1) `tasks list all --include-archived` (50 active + N archived) user CPU delta over `--json` grows from 6.0ms (N=500) to 16.1ms (N=1000), 46.5ms (N=2000), and 173.0ms (N=4000; wall time 1,577ms vs 558ms `--json`, >1.0s overhead); (2) N active root tasks: `tasks list all` user delta 5.4ms -> 14.2ms -> 44.4ms -> 161.5ms (wall 1,683ms at N=4000) and `tasks cleanup` user 9.7ms -> 20.5ms -> 82.3ms -> 268.8ms (wall 1,342ms at N=4000).
- **Recommended fix**: In `status_and_index_audit`, when `literal_paths` exceeds a small threshold (e.g., >32 entries), avoid passing N file-level patterns to `gix`: if no path is at worktree root, collapse positive `gix` pathspecs to deduplicated parent directories (`:(literal)<parent>`); if any path is at root, read immediate entries of `workdir` and pass `:(exclude,literal)<dir>` for top-level directories not referenced by `literal_paths` (such as `storage/`), yielding O(1) patterns instead of N. Keep `check_readable_path_directories` scoped strictly to `literal_paths`, mark unreadable tracked files in the broader scan scope `ASSUME_VALID` in the in-memory index copy so unrelated `chmod 000` files do not abort `gix-status`, and keep the existing O(1) `LiteralPathMatcher` filter at `src/inspect.rs:1174-1178` so all ADR-0008 scoping invariants (`tests/integration/inspect.rs`) remain exact.

---

### Medium / Warning

#### 2. Full-history `String`/`HashSet` path collection and `storage/` traversal on every `tasks create`
- **Location**: `src/store/crud.rs:39-184` (`TaskStore::next_task_number_at`, line 148) and `src/history.rs:229-345` (`history_paths_unsorted`, `collect_tree_paths`)
- **Rationale**: `TaskStore::next_task_number_at` (called on every `tasks create` and `tasks go`) invokes `history_paths_unsorted(self.opened, &tips, "", 2)`. Because every commit on `refs/heads/tasks` creates a new root tree OID (size A) and every archive commit creates a new `archive/<bucket>` tree OID (up to `ARCHIVE_BUCKET_SIZE = 1000`, giving O(B^2) entries per bucket across single-ticket archives), `collect_tree_paths` decodes all entries on every commit, allocates a `String` per entry, and hashes every path into `HashSet<String>` even when unchanged. Passing `directory = "", depth = 2` also walks `storage/` and `storage/<ID>/` artifact subtrees across history, only for `next_task_number_at` (`src/store/crud.rs:158`) to discard every path not in root or a valid archive bucket. Measured with `./target/release/tasks` on realistic history (50 active + N archived, 1 create + 1 archive commit per ticket): `tasks create` takes 46.4ms wall (18.0ms user) at 550 commits, 80.9ms (46.0ms user) at 1,050 commits, 180.4ms (145.2ms user, 3.15x for 2x commits due to O(B^2) bucket growth) at 2,050 commits, and 361.8ms wall (310.2ms user) at 4,050 commits.
- **Recommended fix**: Keep `pub fn history_paths_unsorted` intact for its existing library/test contract, and add a focused raw-tree scanner for `next_task_number_at` that (1) walks only the root tree and `archive/<valid_bucket>/` subtrees (never descending into `storage/` or other directories), deduplicating visited tree OIDs in `HashSet<gix::ObjectId>` without allocating `(ObjectId, String, usize)` keys, and (2) parses ticket prefixes and numbers directly from `TreeRefIter` `&[u8]` filenames to compute `max_num` (preserving overflow-error semantics on `self.config.prefix` and retired-number/prefix-change invariants) with zero per-entry `String` allocations and no `HashSet<String>`/`Vec<String>` of all historical paths.

---

### Low / Info (Pure Simplification)

#### 3. Redundant full-tree `index_from_tree(&new_tree)` walk on every checked-out metadata commit
- **Location**: `src/store/commit.rs:517-602` (`TaskStore::sync_checked_out_worktree_spec`, lines 572-575 and 586-596) and `src/store/commit.rs:453-467` (`commit_spec_locked`)
- **Rationale**: `sync_checked_out_worktree_spec` calls `wt_opened.repo.index_from_tree(&new_tree)` at lines 572-575, recursively walking the entire `refs/heads/tasks` tree (all active tickets, all `archive/<bucket>/` trees, and all `storage/<ID>/` artifact subtrees) to build a full `gix::index::State` in memory on every checked-out metadata commit (`create`, `comment`, `close`, `edit`, `archive`, `unarchive`, `store`, and status updates during `run`/`merge`). Its sole use (lines 586-596) is looking up `entry.id` and `entry.mode` for each item in `upserts`, even though `commit_spec_locked` (`src/store/commit.rs:453-467`) already resolved the exact `(blob_id, u.mode)` for every upsert immediately beforehand.
- **Recommended fix**: Store the resolved `blob_id` on each `UpsertItem` (or pass `&[(UpsertItem, gix::ObjectId)]`) into `sync_checked_out_worktree_spec`, convert `u.mode` (`0o100644` -> `Mode::FILE`, `0o100755` -> `Mode::FILE_EXECUTABLE`) directly, and delete the `new_tree` parameter and `index_from_tree(&new_tree)` call. This removes code and an error path while eliminating an O(total tasks + archive + artifacts) tree walk on every commit.

---

## Excluded Candidates Checked
- `Stat::default()` in `src/store/commit.rs`: measured only 1.4ms delta at 500 tasks (below ADR-0006 bar).
- Repeated `parse_task_record` scans: <1ms (below bar).
- Stateless `watch` polling: excluded to avoid introducing cross-module caches or state plumbing.

## Closed (2026-12-12T10:56:16Z)

Split all findings into focused implementation tasks:

- `TASKS-507`: Avoid O(N^2) literal pathspec matching in status_and_index_audit for large ticket sets (Finding 1)
- `TASKS-508`: Replace history_paths_unsorted call in next_task_number_at with focused raw-tree scanner (Finding 2)
- `TASKS-509`: Remove redundant index_from_tree walk in sync_checked_out_worktree_spec (Finding 3)

Rejected/deferred: None.
