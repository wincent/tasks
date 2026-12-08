# TASKS-380: Eliminate O(N*M) bulk archive/unarchive preflight scans and duplicate prospective filter pass in TaskStore

Status: active

## Description

Split from `TASKS-358` (#2, #5) (Performance audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`). Schedule after dead-code removal in `src/store/mod.rs`.

## References

- `src/store/mod.rs:2088-2148`, `src/store/mod.rs:2208-2212`, `src/store/mod.rs:2338-2386` (`commit_spec_locked`)
- `src/store/mod.rs:2564-2610` (`plan_archive`), `src/store/mod.rs:2614-2681` (`archive_planned_tasks`), `src/store/mod.rs:2684-2720` (`move_tasks`)
- `src/store/mod.rs:3012-3043` (`find_index_obstruction`), `src/store/mod.rs:3045-3065` (`check_index_ticket_duplicates`)

## Problem

1. Bulk `tasks archive` and `tasks unarchive` perform multiple nested O(N * M) scans: per-ticket `self.read(number)` (repeating `fs::read_dir` and committed tree scans N times), per-ticket `lookup_entry_in_tree` (re-decoding and linearly scanning committed root and bucket trees from the ODB N times), and per-upsert/move full scans over `index.entries()` in `find_index_obstruction` and `check_index_ticket_duplicates`. At N=1,200 tasks, `tasks archive -q` preview measured 1,175 ms and `tasks archive 1..1200` measured 2,981 ms (>4.2 s combined).
2. In `commit_spec_locked`, when `!self.checked_out && !spec.bootstrap_checkout`, Step 5 (`lines 2127-2148`) runs `prospective_worktree_config`, `index_from_tree(&base_tree)`, and `validate_mutation_filters` and discards the returned cleaned blobs (`let _ = ...`), and then Step 6's `else` branch (`lines 2369-2386`) immediately runs the exact same three calls again.

## Fix Approach

- Keep all indexing purely local to `src/store/mod.rs` with no cross-module cache or state plumbing and no new dependencies.
- In `commit_spec_locked`, decode each touched committed tree (root plus touched parent/bucket subtrees) once into a local map for Steps 3-4, and perform a single O(M) pass over `index.entries()` to build local path/prefix sets and a `HashMap<usize, Vec<&str>>` of ticket paths for obstruction and duplicate-ticket checks (or use sorted binary search on `index.entries()`).
- In `plan_archive`, `archive_planned_tasks`, `move_tasks`, and `commit_spec_locked`'s move preflight, batch-read each touched root/bucket directory (disk and committed tree) once per operation when moving multiple tickets instead of calling `self.read(number)` N times.
- Retain the `cleaned` blobs returned by Step 5 when `!self.checked_out && !spec.bootstrap_checkout` and delete the duplicate Step 6 `else` branch.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
