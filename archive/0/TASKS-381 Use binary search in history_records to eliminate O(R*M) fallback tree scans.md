# TASKS-381: Use binary search in history_records to eliminate O(R*M) fallback tree scans

Status: merged

## Description

Split from `TASKS-358` (#4) (Performance audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`). Schedule after dead-code removal in `src/history.rs`.

## References

- `src/history.rs:409-470` (`history_records`, `scan_entries`)
- `src/store/history.rs:424` (`TaskHistory::fallback_parent_batch`)

## Problem

Whenever `TaskHistory::last_updates` crosses a commit with more than `HISTORY_DELTA_LIMIT` (128) tree changes (such as any bulk archive commit of >=64 tickets), it falls back to `history_records` for all R unresolved tickets. `history_records` decodes `root_entries` and `bucket_entries` once, then calls `scan_entries` to linearly scan all M entries for each of the R requests, taking O(R * M) time per fallback commit (measured across 10 fallback commits: 32 ms at N=500 -> 64 ms at N=1,000 -> 318 ms at N=2,000).

## Fix Approach

- `decode_tree_entries` yields entries in Git tree sort order (directories sort as `name + "/"`), and `validate_history_prefix` forbids `'/'` in `prefix`, so all entries (both files and directories) whose name starts with `prefix` occupy a strictly contiguous range in Git tree sort order.
- Replace the full linear scan in `scan_entries` with `entries.partition_point` (comparing each entry's Git tree sort key against `prefix`) followed by scanning only the contiguous matching prefix range. This cuts `history_records` from O(R * M) to O(M + R log M) in ~15 lines of safe Rust with zero extra allocations.
- Add unit tests verifying prefix matches across both files and directories (including edge cases where directory names share a prefix with file names, e.g., `foo-1` vs `foo-1.md` vs `foo-1/`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
