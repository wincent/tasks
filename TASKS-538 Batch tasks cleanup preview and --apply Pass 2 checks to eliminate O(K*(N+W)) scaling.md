# TASKS-538: Batch tasks cleanup preview and --apply Pass 2 checks to eliminate O(K*(N+W)) scaling

Status: blocked

## Description

## Problem

In `src/cli/workflow/cleanup.rs` (`cleanup_destination_with_store` lines 296-325, `CleanupPass::select_destination` lines 604-619, `CleanupPass::verify_apply_metadata` / `require_unrecorded_destination_apply` lines 687-736, `clean_merged_worktree` line 805, `clean_merged_branch` lines 852-900, and `run_cleanup` lines 970-1019), cleaning `K` merged task branches alongside `N` tasks and `W` linked worktrees scales as `O(K * (N + W))`:

- In `--apply` Pass 2, each branch opens `TaskStore::open` twice (`select_destination` and `verify_apply_metadata`), runs `cleanup_destination_with_store` twice (`current_head_id` x2, `read_optional`, `require_clean`), calls `store.working_topics()` (`src/store/topics.rs:171-278`, running `status_and_index_audit` across all unarchived tickets + `archive/`, `O(N)` per branch), and calls `list_checkouts_for_cleanup(opened, env)` (opening all `W` linked worktrees via `open_fail_closed`, `O(W)` per branch).
- In preview mode (`apply == false`), `select_destination` runs `cleanup_destination_with_store` per task number (`O(K * N)`), and `clean_merged_worktree` re-calls `list_worktrees(opened)` at line 805 even though `entries` was already collected.

## Fix Approach

- Keep all changes cohesive inside `src/cli/workflow/cleanup.rs` (reusing `BatchTicketReader` from `src/store/scan.rs`), preserving exact lock ordering (`task_lock` -> `checkout_use_lock` -> `merge.lock` -> `metadata_lock` -> ref locks), output ordering, and per-branch TOCTOU/dirty-ticket semantics.
- **Preview (`apply == false`)**: Pre-read candidate task numbers via a single `BatchTicketReader`, open the `tasks/` worktree once, verify cleanliness of all candidate ticket paths in a single `status_and_index_audit(&wt, false, Some(&all_rel_paths))` call, and pass the already-collected `list_worktrees` slice into `verify_worktree_removable` instead of re-listing per worktree.
- **Apply (`apply == true`)**: In Pass 2 (pure ref deletions with no worktree mutations or external hooks), after unlocked ancestry/merge-simulation preflight, try-lock eligible branches' `task_lock`s in sorted task-number order (skipping busy tasks individually as today), acquire `_metadata_lock` once for the batch, run a single `TaskStore::open` + `BatchTicketReader` + single `status_and_index_audit` over candidate ticket paths + single `working_topics()` + single `list_checkouts_for_cleanup` under lock, and execute each branch's CAS `RefTransaction` against the pinned `refs/heads/tasks` head.
- Verify all existing cleanup TOCTOU, busy-task, and dirty-ticket tests in `tests/integration/cleanup.rs` pass unchanged, and add coverage for multi-branch Pass 2 batching with mixed clean/dirty/busy/unrecorded-destination branches.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
