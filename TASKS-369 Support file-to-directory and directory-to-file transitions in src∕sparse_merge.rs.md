# TASKS-369: Support file-to-directory and directory-to-file transitions in src/sparse_merge.rs

Status: active

## Description

Split from `TASKS-360` (#2) (Correctness audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/sparse_merge.rs:778-789` (`plan_sparse_transition`)
- `src/sparse_merge.rs:904-945` (`check_worktree_path_clean`)

## Problem

Both `merge_clean_into_index` and `sparse_checkout_trees` fail on completely clean worktrees whenever a commit replaces a tracked file with a directory or replaces a tracked directory with a file:

- File-to-directory (`foo` deleted, `foo/bar` added): `fs::symlink_metadata("workdir/foo/bar")` returns `ENOTDIR` (`os error 20`) while `workdir/foo` is still a regular file. Line 906 only handles `ErrorKind::NotFound`, so line 907 aborts with `SparseMergeError::Other("Not a directory (os error 20)")` before reaching `check_no_symlinked_parents` or `apply_sparse_plan`.
- Directory-to-file (`foo/bar` deleted, `foo` added): `fs::symlink_metadata("workdir/foo")` returns `Ok(meta)` with `meta.is_dir() == true` while `current_entry` is `None`. Line 941 unconditionally rejects it as `SparseMergeError::DirtyWorktree` even when every file inside `workdir/foo` is tracked and scheduled for deletion.

## Fix Approach

- Precompute `scheduled_deletes` (`omitted || !has_next`) before invoking `check_worktree_path_clean` in `plan_sparse_transition`.
- When `fs::symlink_metadata(&full)` returns `ENOTDIR`, return `Ok(false)` if a strict ancestor prefix of `path` is a tracked entry in `scheduled_deletes` (still relying on `check_no_symlinked_parents` for symlink/non-directory safety).
- When `current_entry` is `None` and `meta.file_type().is_dir()`, recursively verify without following symlinks that every file inside `full` belongs to `scheduled_deletes` (rejecting as `DirtyWorktree` if any untracked, ignored, or surviving file exists) and return `Ok(false)` when clean.
- Add integration tests covering clean file-to-directory and directory-to-file merges and checkouts, plus a negative test ensuring a directory containing an untracked file is still rejected as `DirtyWorktree`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
