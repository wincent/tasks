# TASKS-371: Handle core.symlinks = false in src/sparse_merge.rs and src/worktrees.rs

Status: active

## Description

Split from `TASKS-360` (#3) (Correctness audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/sparse_merge.rs:958-1064` (`check_worktree_path_clean`)
- `src/sparse_merge.rs:1127-1185` (`apply_sparse_plan`)
- `src/worktrees.rs:770-816` (`materialize_worktree_with_frozen_config`)

## Problem

When `core.symlinks = false`, Git materializes `Mode::SYMLINK` entries as plain regular files containing raw symlink target bytes without applying smudge or `working-tree-encoding` filters. Currently:

1. `check_worktree_path_clean` (`src/sparse_merge.rs:958-1064`) only accepts `Mode::SYMLINK` when `meta.file_type().is_symlink()`, rejecting symlink-as-file entries at line 1060 as `DirtyWorktree("checkout would overwrite changed file type")`.
2. `apply_sparse_plan` (`src/sparse_merge.rs:1127`) and `materialize_worktree_with_frozen_config` (`src/worktrees.rs:770`) gate only `write_worktree_symlink` on `mode == Mode::SYMLINK && symlinks`, letting `!symlinks` fall into the regular-file branch where `pipeline.convert_to_worktree` applies CRLF/encoding filters to the symlink target bytes.

## Fix Approach

- Pass `symlinks: bool` (derived from `core.symlinks`) into `check_worktree_path_clean`; when `entry.mode == Mode::SYMLINK && !symlinks`, open the regular file with `open_regular_file(&full, true)` and hash its raw bytes directly against `entry.id` without clean filters.
- In `apply_sparse_plan` and `materialize_worktree_with_frozen_config`, handle `mode == Mode::SYMLINK && !symlinks` by writing `&blob.data` verbatim via `write_worktree_file` without running `pipeline.convert_to_worktree`.
- Add integration tests verifying worktree creation and clean merge/checkout of tracked symlinks under `core.symlinks = false` (including with `core.autocrlf = true` or text attributes enabled).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
