# TASKS-367: Fix symlink and TOCTOU gaps in src/sparse_merge.rs preflight, parent pruning, and MERGE_HEAD writes

Status: active

## Description

Split from `TASKS-359` (#4, `src/sparse_merge.rs` portion) (Security audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/sparse_merge.rs:433-438` (`merge_clean_into_index`)
- `src/sparse_merge.rs:778-885` (`plan_sparse_transition`, `check_worktree_path_clean`)
- `src/sparse_merge.rs:1104`, `src/sparse_merge.rs:1233-1243` (`apply_sparse_plan`, `prune_empty_parents`)
- `src/safe_fs.rs` (`check_no_symlinked_parents`, `remove_worktree_entry`, `open_regular_truncate`)

## Problem

Three localized filesystem operations in `src/sparse_merge.rs` fall back to path-based syscalls where ADR-0008 and sibling paths use directory-FD or `O_NOFOLLOW` primitives:

1. `plan_sparse_transition` runs `check_worktree_path_clean` (which opens `full` via `open_regular_file(&full, true)` -- only `O_NOFOLLOW` on the final leaf -- and reads it with `read_to_end`) before `check_no_symlinked_parents` (`line 882`), allowing a symlinked parent directory inside the worktree to be traversed and read before rejection.
2. `prune_empty_parents` (`line 1233`) calls path-based `fs::remove_dir(d)` immediately after `remove_worktree_entry` used directory-FD `*at` syscalls, letting a swapped ancestor symlink direct `rmdir` outside `workdir`.
3. `merge_clean_into_index` (`line 434`) writes `MERGE_HEAD` via plain `fs::write` rather than `O_NOFOLLOW | O_NONBLOCK`, which would follow a pre-existing symlink or block on a FIFO if invoked without an upstream `require_idle` guard.

## Fix Approach

- Run `check_no_symlinked_parents` on candidate worktree paths before `check_worktree_path_clean` opens or reads files from disk (or open tracked files via a directory-FD helper anchored at `workdir`).
- Reimplement `prune_empty_parents` using `safe_fs::remove_worktree_entry` on each relative parent path instead of path-based `fs::remove_dir`.
- Write `MERGE_HEAD` in `merge_clean_into_index` via `safe_fs::open_regular_truncate` (or `O_CREAT | O_EXCL | O_NOFOLLOW | O_NONBLOCK`).
- Add regression tests covering symlinked parent directories during sparse transition preflight, symlinked `MERGE_HEAD` rejection, and parent directory pruning safety.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
