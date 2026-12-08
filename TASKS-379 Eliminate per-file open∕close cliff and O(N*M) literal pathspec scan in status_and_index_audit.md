# TASKS-379: Eliminate per-file open/close cliff and O(N*M) literal pathspec scan in status_and_index_audit

Status: merged

## Description

Split from `TASKS-358` (#1, #3) (Performance audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`). Schedule after dead-code removal in `src/inspect.rs`.

## References

- `src/inspect.rs:699-705` (`matches_literal_paths`)
- `src/inspect.rs:805-841`, `src/inspect.rs:870-879`, `src/inspect.rs:998` (`status_and_index_audit`)
- `tests/hardening_regressions.rs:1373` (scoped unreadable-directory boundary test)

## Problem

1. `status_and_index_audit` calls `open_regular_file(&full, true)` (`open` + `fstat` + `close`) sequentially on every in-scope tracked file in the index. On a 10,000-file repository on macOS APFS, 10,000 `open`/`fstat`/`close` calls take ~1.42 s vs 22 ms for 10,000 `lstat` calls. Because `tasks merge` calls `status_and_index_audit(..., None)` up to 5 times, a 1-file fast-forward `tasks merge` on a 10k-file repo measured 12.9 s (7.8 s detached) and `tasks cleanup` preview measured 1.6-3.1 s per worktree (vs 30 ms for `git status --porcelain`).
2. `matches_literal_paths` linearly scans the entire `literal_paths` slice for every entry in `index.entries()` (`line 824`) and `by_path` (`line 998`), producing O(N * M) work whenever `tasks list`/`search` displays N tasks or bulk `tasks archive` moves N tasks.

## Fix Approach

- Cache `euid = crate::sys::geteuid()` once before the index audit loop and inspect each in-scope tracked file via `fs::symlink_metadata(&full)` (`lstat`) first. Skip `NotFound` and non-regular files, and only call `open_regular_file(&full, true)` when `meta.uid() != euid`, `(meta.mode() & 0o400) == 0`, or lstat metadata (`mtime`, `ctime`, `size`, `ino`) differs from `entry.stat`. This uses zero `unsafe` code, zero new dependencies, and preserves fail-closed `STATUS_WT_UNREADABLE` detection for `chmod 000` (even under `core.trustctime=false`), foreign-owned files, ACL changes, and modified files.
- Replace linear `matches_literal_paths` with a local `HashSet<&str>` inside `status_and_index_audit` that checks exact membership plus `'/'`-delimited ancestor prefixes in O(path depth). When `literal_paths` is non-empty and contains only exact file paths, look up tracked entries via `index.entry_by_path` instead of scanning every index entry. Preserve the scoped unreadable-directory boundary (`tests/hardening_regressions.rs:1373`): do not collapse root-level file pathspecs to `""`.
- Add or verify regression tests for unreadable tracked files (`chmod 000`, `core.trustctime=false`) and scoped unreadable sibling directories.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
