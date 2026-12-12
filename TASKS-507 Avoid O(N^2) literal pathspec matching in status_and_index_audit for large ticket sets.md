# TASKS-507: Avoid O(N^2) literal pathspec matching in status_and_index_audit for large ticket sets

Status: merged

## Description

Split from `TASKS-489` (Finding 1).

## Problem

In `src/inspect.rs:850-1181` (`status_and_index_audit`, specifically lines 1047-1057), every entry in `literal_paths` is converted into a separate `:(literal)<path>` pattern passed to `gix::status::Platform::into_iter(patterns)`. Two common user-facing callers pass up to N individual ticket paths: `print_task_listing` (`src/cli/mod.rs:695-697`, used by `tasks list`, `tasks search`, and `tasks archive --query`) and `TaskStore::working_topics` (`src/store/topics.rs:176-194`, used by `tasks cleanup` and post-merge auto-removal). Inside `gix-status`, `gix-pathspec::Search` linearly scans all N patterns for every candidate entry M >= N, producing O(N^2) work (measured >1.0s overhead on `tasks list all --include-archived` and `tasks cleanup` at N=4000).

## Fix Approach

- In `src/inspect.rs::status_and_index_audit`, when `literal_paths` exceeds a small threshold (e.g., >32 entries), avoid passing N file-level patterns to `gix`:
  - If no path is at worktree root, collapse positive `gix` pathspecs to deduplicated parent directories (`:(literal)<parent>`).
  - If any path is at root, read immediate entries of `workdir` (via safe FD/dir listing without following symlinks) and pass `:(exclude,literal)<dir>` for top-level directories not referenced by `literal_paths` (e.g., excluding `storage/`), yielding O(1) patterns instead of N.
- Keep `check_readable_path_directories` scoped strictly to `literal_paths`, mark unreadable tracked files outside `literal_paths` within the broader scan scope `ASSUME_VALID` in the in-memory index copy so unrelated `chmod 000` files do not abort `gix-status`, and preserve the existing O(1) `LiteralPathMatcher` filter at `src/inspect.rs:1174-1178` so all ADR-0008 scoping invariants (`tests/integration/inspect.rs`) remain exact.
- Keep all code safe Rust (`#![deny(unsafe_code)]` per `docs/adrs/0014-unsafe-rust-posture.md`) and add no new dependencies (`docs/adrs/0005-minimize-dependency-footprint.md`).
- Add regression tests in `tests/integration/inspect.rs` exercising the >32-path threshold with unrelated `chmod 000` files, root + `archive/<bucket>/` mixes, and `storage/` exclusion.

## Verification

- `bin/test` (including `cargo test --test integration inspect` and full suite)
- `bin/vet`
- `bin/check-format`
