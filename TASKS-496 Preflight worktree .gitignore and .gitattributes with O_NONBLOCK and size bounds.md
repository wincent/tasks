# TASKS-496: Preflight worktree .gitignore and .gitattributes with O_NONBLOCK and size bounds

Status: active

## Description

Split from `TASKS-490` (Finding 2).

## Problem

While `discovery::preflight_excludes_and_attributes` preflights `core.excludesFile`, `core.attributesFile`, and `<commondir>/info/{exclude,attributes}`, in-worktree `.gitignore` and `.gitattributes` files are opened directly by `gix-worktree` (`gix_glob::search::pattern::List::from_file` -> `gix_fs::open_read_only_no_follow`), which opens with `O_NOFOLLOW` only (no `O_NONBLOCK`) and calls unbounded `read_to_end`. A FIFO or oversized file named `.gitignore` or `.gitattributes` in any walked worktree directory hangs `tasks` (`status`, `list`, `check`, `merge`, `cleanup`, `create`, etc.) in `open(2)` or reads unbounded bytes, violating `docs/adrs/0008-security-trust-boundaries.md`.

Affected sites:
- `src/inspect.rs:680-725` (`ReadableDirWalk::visit`)
- `src/inspect.rs:550-585` (`check_readable_path_directories`)
- `src/inspect.rs:907-940` (`status_and_index_audit`)
- `src/store/commit.rs:803-850` (`validate_mutation_filters`)

## Fix Approach

- Add a focused FD-anchored helper (using existing `src/sys/fs.rs` primitives `sys::fstatat_nofollow` / `sys::openat_readonly_nofollow` with `O_NONBLOCK | O_NOFOLLOW` and `MAX_CONFIG_BYTES`) that inspects `.gitignore` and `.gitattributes` inside an already-opened `dir_fd`, ignoring missing files, symlinks, and directories (matching Git), and failing closed on FIFOs, devices, or oversized files.
- Call this preflight in `ReadableDirWalk::visit` before `self.is_excluded(...)` and in `check_readable_path_directories` before `gix::Repository::status` / `attributes_only`.
- Apply the same bounded non-blocking preflight along touched path ancestors in `src/store/commit.rs::validate_mutation_filters` when `AttrSource::WorktreeThenIdMapping` is used.
- Add regression tests with FIFO and oversized `.gitignore` and `.gitattributes` entries in `tests/integration/inspect.rs` (and unit/integration coverage for `validate_mutation_filters`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
