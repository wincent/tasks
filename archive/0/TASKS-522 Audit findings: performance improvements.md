# TASKS-522: Audit findings: performance improvements

Status: closed

## Description

Read-only performance audit across all 44 production files under `src/` at `HEAD` `08cc973e3c9f20f30ba59afccfbea4fa6321a3d4`, evaluated against `docs/adrs/0005-minimize-dependency-footprint.md`, `docs/adrs/0013-rust-and-gitoxide-port.md`, and `docs/adrs/0014-unsafe-rust-posture.md`.

Most hot paths in the Rust/`gix` port are already well-optimized (notably `TaskHistory::last_updates` frontier walk, `scan_topic_blobs`, `BatchTicketReader`, `BROAD_PATHSPEC_THRESHOLD` scoped dirwalk, and `ActivityState` directory caching). Three genuine asymptotic scaling cliffs clear the strict cost-benefit bar:

- High impact: 1
- Medium impact: 2

## High Impact

### 1. `O(K * (N + W))` scaling cliff in `tasks cleanup` / `tasks cleanup --apply`

- **Locations**: `src/cli/workflow/cleanup.rs:296-325` (`cleanup_destination_with_store`), `src/cli/workflow/cleanup.rs:604-619` (`CleanupPass::select_destination`), `src/cli/workflow/cleanup.rs:687-736` (`CleanupPass::verify_apply_metadata`, `CleanupPass::require_unrecorded_destination_apply`), `src/cli/workflow/cleanup.rs:805` (`clean_merged_worktree`), `src/cli/workflow/cleanup.rs:852-900` (`clean_merged_branch`), `src/cli/workflow/cleanup.rs:970-1019` (`run_cleanup` Pass 1 and Pass 2 loops), and `src/store/topics.rs:171-278` (`TaskStore::working_topics`).
- **Rationale**: Because `tasks merge` removes linked task worktrees automatically while leaving merged `refs/heads/task/*` branches until cleanup, realistic repositories accumulate `K = 50-300+` merged task branches alongside `N` tasks in `tasks/` (523 files in this repository) and `W` linked worktrees. In `--apply` mode, Pass 2 executes per branch: (1) `select_destination(n)` opens a new `TaskStore::open` (`list_worktrees` + `open_fail_closed(tasks/)` + `verify_history_independence`) and runs `cleanup_destination_with_store` (`store.current_head_id()` twice -> 2 `open_fail_closed(tasks/)`, `store.read_optional(n)` -> root/bucket `read_dir` + tree scan, and `store.require_clean(&[&rel])` -> another `open_fail_closed(tasks/)` + 2 index parses + `status_and_index_audit`); (2) under `_metadata_lock` and `RefTransaction`, `verify_apply_metadata` opens another `TaskStore::open`, repeats `cleanup_destination_with_store`, and calls `require_unrecorded_destination_apply`, which caches `committed_topics_at(head_id)` but calls `store.working_topics()` unconditionally on every branch (running `status_and_index_audit(&wt, true, Some(&scope_refs))` over every unarchived ticket plus `archive/`, `O(N)` per branch); and (3) `clean_merged_branch` calls `list_checkouts_for_cleanup(opened, env)`, running `open_fail_closed` on all `W` linked worktrees and the primary checkout (`O(W)` per branch). On this repository (`status` = 23.7 ms, 0-branch `cleanup` = 13.4 ms), this totals ~10 `open_fail_closed(tasks/)` calls, `W` full worktree opens, 1 full `working_topics()` scan, and 2 `require_clean` scans per branch (~50-100 ms/branch, scaling as `O(K * (N + W))`). Even in preview mode (`apply == false`), `select_destination(n)` runs `cleanup_destination_with_store` once per task number (`O(K * N)`), and `clean_merged_worktree` calls `list_worktrees(opened)` per worktree even though `entries` was already collected.
- **Recommended fix**: Keep all changes cohesive inside `src/cli/workflow/cleanup.rs` (reusing `BatchTicketReader` from `src/store/scan.rs`), preserving exact lock ordering (`task_lock` -> `checkout_use_lock` -> `merge.lock` -> `metadata_lock` -> ref locks), output ordering, and TOCTOU guarantees. In preview mode (`apply == false`), pre-read candidate task numbers via a single `BatchTicketReader`, open `tasks/` once, verify cleanliness of all candidate ticket paths in a single `status_and_index_audit(&wt, false, Some(&all_rel_paths))` call, and pass the already-collected `list_worktrees` slice into `verify_worktree_removable`. In `--apply` Pass 2 (pure ref deletions with no worktree mutations or external hooks), after unlocked ancestry/merge-simulation preflight, try-lock eligible branches' `task_lock`s in sorted task-number order (skipping busy tasks individually as today), acquire `_metadata_lock` once for the batch, run a single `TaskStore::open` + `BatchTicketReader` + single `status_and_index_audit` over candidate ticket paths + single `working_topics()` + single `list_checkouts_for_cleanup` under lock, and execute each branch's CAS `RefTransaction` against the pinned `refs/heads/tasks` head. This reduces Pass 2 from `O(K * (N + W))` to `O(K + N + W)`.

## Medium Impact

### 2. `O(total tasks history)` DAG and tree scan on every `tasks create` and `tasks go`

- **Locations**: `src/store/crud.rs:40-176` (`TaskStore::next_task_number_at`), `src/store/crud.rs:181-241` (`TaskStore::create_task`), and `src/store/crud.rs:681-784` (`scan_historical_max_task_number`).
- **Rationale**: Every `tasks create` and `tasks go` acquires the global metadata lock (`<common_dir>/tasks/lock`) and calls `scan_historical_max_task_number`, which BFS-walks the entire commit history reachable from `refs/heads/tasks` and all `refs/remotes/*/tasks` back to the root commit. Because nearly every metadata commit (`create`, `active`, `done`/`merged`/`closed`, `comment`, `archive`) creates a new `root_tree_id` (and archive commits create new `archive/<bucket>/` tree OIDs), the scan decompresses `O(C)` commits and `O(C)` unique root trees and iterates `O(C * R + A * B)` tree entries on every single task creation, unbounded over repository lifetime and superlinear (`O(N^2)`) as `R` or archive buckets grow. On this 324-task repository (`HEAD 08cc973`), `refs/heads/tasks` already has 1,580 commits, 1,566 unique root trees, and ~130,684 root tree entries scanned on every `tasks create`/`tasks go`.
- **Recommended fix**: Mirror the existing content-addressed, best-effort local witness pattern in `verify_history_independence` (`src/store/bootstrap.rs:523-582`, `<common_dir>/tasks/history-independence`) directly inside `src/store/crud.rs`. Persist a bounded witness file (e.g., up to 64 `(commit_oid, prefix, max_num)` entries) in `<common_dir>/tasks/` updated under the already-held metadata lock on `Ok` scans. Because a commit's ancestor DAG is immutable and content-addressed, `max_num(commit_oid, current_prefix)` is a pure function: when `scan_historical_max_task_number`'s BFS encounters a cached `(commit_id, current_prefix) -> M`, it updates `*max_num = (*max_num).max(M)` and stops expanding `commit_id`'s parents. Unseen tips, force-pushes, newly fetched remotes, and prefix changes walk down to the nearest cached ancestor (or root), reducing common-case `tasks create` / `tasks go` from `O(total history)` to `O(commits since last create)` with zero new dependencies and 100% preserved semantics.

### 3. `O(total repo trees)` full-tree unpacking (twice) and 5x full-index `BTreeMap` cloning in `src/sparse_merge.rs`

- **Locations**: `src/sparse_merge.rs:160-177` (`index_to_map`), `src/sparse_merge.rs:377-404` (`merge_clean_into_index`), `src/sparse_merge.rs:474-513` (`sparse_checkout_trees`), `src/sparse_merge.rs:775-845` (`plan_sparse_transition`), and `src/sparse_merge.rs:1244-1399` (`apply_sparse_plan`).
- **Rationale**: `sparse_checkout_trees` executes on every `tasks merge` (including fast-forward merges) when the destination branch is checked out, while holding global `merge.lock`, `metadata_lock`, and ref locks (`src/cli/workflow/merge.rs:765-777`). Even for a 1-file merge in a large repository: (1) `sparse_checkout_trees` calls `opened.repo.index_from_tree(&base_tree_id)` and `opened.repo.index_from_tree(&target_tree_id)` (and `merge_clean_into_index` similarly calls `index_from_tree` on `our_tree_id` and `merged_tree_id`), recursively loading and decompressing every Git tree object in the entire repository twice even when 99.99% of subtrees have identical OIDs; and (2) `plan_sparse_transition` converts all three sorted `gix::index::State`s into three full `BTreeMap<BString, EntrySnap>` maps (`before`, `after`, `current`) plus a `BTreeSet<BString>` cloning every path in the repository (`all_paths`), and then `apply_sparse_plan` rebuilds two more full `BTreeMap<BString, EntrySnap>` maps (`after_map` and `updated_map`) before copying everything back into a new `gix::index::State` and re-sorting it.
- **Recommended fix**: Keep all changes self-contained inside `src/sparse_merge.rs` with zero new dependencies. In `sparse_checkout_trees` (and for `before`/`after` diffing in `merge_clean_into_index`), diff `base_tree` vs `target_tree` via `diff_tree_to_tree` (already used in `src/sparse_merge.rs:517`), which skips identical subtree OIDs in `O(changed_files * tree_depth)` instead of unpacking all repository trees twice with `index_from_tree`. When `policy.enabled == false`, only paths returned by the tree diff can change or conflict, eliminating both `index_from_tree` calls and full-index `BTreeMap` construction. When `policy.enabled == true`, operate directly on the already-sorted `gix::index::State::entries()` slices and build `next_state` directly from `current_index` plus `plan.updates` without calling `index_to_map` five times or cloning `all_paths` into a `BTreeSet`.

## Baseline Measurements & Verified Exclusions

Read-only timing measurements on this repository (`HEAD 08cc973`, `target/release/tasks`, 324 tasks / 88 unarchived / 523 files on `refs/heads/tasks` / 1,580 `tasks` commits / 2,413 files in `.git/tasks/`):

- `tasks` (bare recent): 36.6 ms median
- `tasks list`: 36.3 ms median
- `tasks list all`: 33.3 ms median
- `tasks list --include-archived all`: 65.9 ms median
- `tasks list --include-archived --query updated:>=30.days.ago all`: 207.7 ms median (~0.09 ms/commit across 1,580 commits)
- `tasks status`: 23.7 ms median
- `tasks check`: 39.5 ms median
- `tasks cleanup` (0 task branches): 13.4 ms median

Deliberately excluded after verification (do not clear the strict cost-benefit bar): `src/cli/workflow/watch.rs` (`run_watch_engine` 250 ms poll, ~23.7 ms total), `src/inspect.rs` (`status_and_index_audit` full-index external-filter preflight, explicitly tested at `tests/integration/inspect.rs:920-934`), `src/store/task.rs` (`parse_task_record`), `src/store/scan.rs` (double UTF-8 check), `src/history.rs` (`commit_info` `shallow_commits()`), and `src/inspect.rs` (`index_matches_commit` crash-recovery fallback).

## Closed (2026-12-13T09:20:14Z)

Split into focused tasks:

- TASKS-538: Batch tasks cleanup preview and --apply Pass 2 checks to eliminate O(K*(N+W)) scaling (Finding 1)
- TASKS-539: Add bounded content-addressed ancestor witness cache for scan_historical_max_task_number (Finding 2)
- TASKS-540: Replace full-tree index_from_tree unpacking and repeated index map cloning in src/sparse_merge.rs (Finding 3)

Rejected or deferred: None.
