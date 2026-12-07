# TASKS-326: Support live tasks/ worktree scanning, partial-error listings, relaxed display read, check completeness, and batched updated: history

Status: merged
Topic: rust

## Description

Bring `TaskStore` read/scan/check/history semantics (`src/store/mod.rs`, `src/inspect.rs`) and listing/display commands (`bare`, `list`, `search`, `show`, `check`) into full parity with Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **Checked-out `tasks/` worktree validation & live scanning (`src/store/mod.rs:54-88, 191-495`)**:
  - Validate the `tasks/` checkout on `TaskStore::open` (matching Go `store.Inspect` / `openWithDetailed`): reject file/symlink obstructing `tasks`, unregistered `tasks/` directory, wrong branch/detached HEAD, or `refs/heads/tasks` checked out at a different path; reject symbolic `default_target_branch` (`src/store/mod.rs:73-78`); distinguish non-regular `.tasks.yml` (symlink/tree/gitlink) from missing `.tasks.yml` in `lookup_blob_oid_in_tree` (`src/store/mod.rs:1016`).
  - When `self.checked_out` is true, scan and read task files from `self.worktree_path` on disk (using `O_NOFOLLOW` regular-file reads) rather than always reading committed `refs/heads/tasks` blobs, falling back to `self.head_id` only in prospective mode. This makes uncommitted edits, untracked tasks `(?)`, local deletions, and uncommitted invalid files visible to `bare`, `list`, `search`, `show`, `check`, and `worktree`.
- **Structural validation, partial errors, and `check` completeness (`src/store/mod.rs:197-450`, `src/inspect.rs:259`)**:
  - Port Go's `buildScanSkeleton` and `archiveEntries` (`internal/store/task.go:971-1114`, `internal/store/archive.go:30-50`): skip only dotfiles and root `storage`/`archive` dirs; report unrecognized/malformed filenames, wrong prefixes, unexpected directories, non-tree `archive`/`storage`, misbucketed archived tickets (`in_ticket_location`), and non-UTF-8 committed filenames (via raw byte UTF-8 check in `src/inspect.rs:259` `tree_at`).
  - Detect duplicate ticket numbers, exclude both sides from content parsing, report `<path>: duplicate <ID> (also <prev_path>)`, and sort ticket content errors numerically by ticket number (`TEST-2` before `TEST-10`).
  - Accumulate scan errors instead of failing fast so `bare`, `list`, and `search` print all valid matching tasks on stdout (both text and `--json`), suppress empty-state hints (`No tasks yet` / `No tasks match`) when errors exist, write `tasks: incomplete task results: ...` to stderr, and exit 1.
- **Relaxed display read & latest-task scan (`src/store/mod.rs`, `src/cli/mod.rs:770-782`)**:
  - Add `TaskStore::read_for_display` (regular-file + UTF-8 + uniqueness checks only, without `parse_task_record` status/heading/conflict rejection) and `TaskStore::read_latest` (scan root entry names for max ticket number without reading all blobs, then delegate to `read_for_display` with `include_archived = false`). Use these in `cmd_show` (and `read_for_display` in `cmd_worktree`) so malformed tasks can be inspected and duplicate/symlink highest-numbered tasks are never masked.
- **Batched `updated:` history (`src/store/mod.rs:606-641`, `src/cli/mod.rs:619`)**:
  - Replace uncached first-parent `task_updated_unix` with batched `TaskHistory` using `src/history.rs`: key by ticket number across root and canonical archive bucket (ignoring archive/unarchive moves and mode-only changes), follow matching `(basename, blob_oid)` across merge-commit parents, and prefetch once per query. Verify both correctness on archived/merged tasks and performance (~0.3s vs >15s timeout on 320 tasks).
- **Bare / `list` / `search` command parity (`src/cli/mod.rs:410-650`)**:
  - Fix `cmd_bare_recent`: propagate repository/store/scan/activity errors instead of swallowing them into general help + exit 0; print valid recent tasks + general help + `incomplete task results:` + exit 1 on partial scan errors.
  - Remove `find_task_worktree` fallback in `cmd_list --verbose` when no `claim-<N>.json` exists (matching Go `command_listing.go:79-88`).
  - Emit plain `" (archived)"` (not `\x1b[2m(archived)\x1b[0m`) on TTY output in `print_task_listing` (preserving intentional green `open` `\x1b[32mopen\x1b[0m`).
  - Propagate `status_and_index_audit` errors in `print_task_listing` (`src/cli/mod.rs:410`) instead of swallowing with `if let Ok(...)`.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add integration tests covering live worktree edits/untracked `(?)`/local deletes, partial-error `bare`/`list`/`search` (text + `--json`), `check` structural errors/misbucketed archives/non-UTF-8 committed filenames/symbolic `default_target_branch`/symlink `.tasks.yml`, `show` on malformed/duplicate/symlink tasks, and `updated:` across archive moves & 2nd-parent merges plus benchmark on a multi-hundred-task store.

## Merged (2026-12-07T10:45:22Z)

Merged into `rust` at `c75a39f4c62c5c64f894f8537e22e67fdbabf85b`.
