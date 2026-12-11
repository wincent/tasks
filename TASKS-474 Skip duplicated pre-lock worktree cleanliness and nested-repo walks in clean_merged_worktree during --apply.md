# TASKS-474: Skip duplicated pre-lock worktree cleanliness and nested-repo walks in clean_merged_worktree during --apply

Status: merged

## Description

Source: `TASKS-453` (Performance Finding 2b — pure simplification + real latency win on worktrees with `target/` or `node_modules/`).

## Problem

In `src/cli/workflow/cleanup.rs:781-811`, `clean_merged_worktree` opens `wt_open`, runs `require_clean_worktree(&wt_open)`, scans `list_worktrees(opened)` for nested worktrees, and runs `check_no_nested_git_repos(&target)` (which recursively walks every directory in the worktree, including ignored `target/` or `node_modules/` trees). In `--apply` mode, lines 849-858 then call `remove_worktree_with_cwd` (`src/inspect.rs:1329-1445`), which immediately repeats all four checks under lock. On real repositories with large `target/` or `node_modules/` directories, walking the entire directory tree twice wastes hundreds of milliseconds to seconds per removed worktree.

## Fix Approach

- In `clean_merged_worktree` (`src/cli/workflow/cleanup.rs:781-811`), run the pre-lock `wt_open` cleanliness, nested-worktree, and `check_no_nested_git_repos` checks only in preview mode (`!apply`), relying on `remove_worktree_with_cwd`'s identical locked checks in `--apply` mode.
- Unify the dirty-worktree diagnostic in `remove_worktree_with_cwd` (`src/inspect.rs:1395`, currently `"worktree has ...; preserve local changes before cleanup"`, which has zero test assertions on that exact wording) to preserve the `"worktree is dirty: ..."` phrasing expected by `tests/integration/cleanup.rs:1029` (and verify preview vs `--apply` diagnostics stay consistent for dirty worktrees, skip-worktree entries, submodules, nested worktrees, and nested `.git` repos).
- Keep all ADR-0009 locking and fresh per-candidate verification invariants intact.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
