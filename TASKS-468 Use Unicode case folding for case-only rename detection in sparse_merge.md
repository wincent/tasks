# TASKS-468: Use Unicode case folding for case-only rename detection in sparse_merge

Status: active

## Description

Source: `TASKS-455` (Correctness Finding 5).

## Problem

In `src/sparse_merge.rs:753` (`plan_sparse_transition`) and `src/sparse_merge.rs:979` (`check_worktree_path_clean`), case-only rename detection on case-insensitive filesystems keys and probes `removed_by_lower` using `.to_ascii_lowercase()`. On macOS APFS (which performs Unicode case-folding, where e.g. `Café.txt` and `café.txt` share `(st_dev, st_ino)`), clean non-ASCII case-only renames miss `removed_by_lower` and fail with `SparseMergeError::DirtyWorktree`.

## Fix Approach

- Replace `.to_ascii_lowercase()` with `.to_lowercase()` at `src/sparse_merge.rs:753` and `src/sparse_merge.rs:979`, keeping the existing `(dev, ino)` identity check at line 989 (which prevents false positives on case-sensitive filesystems) and matching `validate_destination_name` (`fc1c538`).
- Add a test in `tests/integration/sparse_merge.rs` (or unit test in `src/sparse_merge.rs`) covering a clean non-ASCII case-only rename on case-insensitive filesystems.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
