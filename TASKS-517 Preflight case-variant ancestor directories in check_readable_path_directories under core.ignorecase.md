# TASKS-517: Preflight case-variant ancestor directories in check_readable_path_directories under core.ignorecase

Status: active

## Description

Follow-up from the final review sweep of `TASKS-495`..`TASKS-515` (`a24f3875..b065aed2`, cross-task interaction between `TASKS-496` and `TASKS-507`).

## Problem

In `src/inspect.rs`, `status_and_index_audit` reads `core.ignorecase` from `opened.effective_records` (line 1210), which an untrusted repository can set to `true` in `.git/config` even on a case-sensitive Linux filesystem. `build_broad_pathspecs` (`src/inspect.rs:798-803`), `ScopedDirwalkDelegate::can_recurse` (`src/inspect.rs:923-934`), and `gix-dir` honor `core.ignorecase = true` and recurse into differently-cased ancestor directories (for example, `Archive/` when `literal_paths` requests `archive/TASKS-1.md`). However, `check_readable_path_directories` (`src/inspect.rs:582`) only probes exact-case components with `sys::fstatat_nofollow(&parent_fd, &c_comp)`, skipping readability checks and `preflight_worktree_dir_rules` for `Archive/`. On case-sensitive filesystems, a FIFO or oversized `Archive/.gitignore` or `Archive/.gitattributes` (or unreadable `Archive/locked`) bypasses `TASKS-496`'s non-blocking bounded preflight, violating `docs/adrs/0008-security-trust-boundaries.md`.

## Fix Approach

- Pass `ignore_case: bool` into `check_readable_path_directories` (`src/inspect.rs`).
- When `ignore_case` is `true` and exact `sys::fstatat_nofollow(&parent_fd, &c_comp)` returns `Ok(None)`, scan `parent_fd` via `sys::read_dir_entry_names` for ASCII case-insensitive matches (matching `gix`'s `core.ignorecase` behavior) and open/preflight every matching real directory (failing closed on unreadable directories and FIFO/oversized `.gitignore`/`.gitattributes` rules, and walking any matched target directories).
- Preserve existing exact-case fast path when `ignore_case` is `false` or when the exact component matches.
- Add regression tests in `tests/integration/inspect.rs` verifying that `core.ignorecase = true` with a differently-cased ancestor directory containing a FIFO/oversized `.gitignore` or `.gitattributes` (and unreadable subdirectory) fails closed without blocking.

## Verification

- `bin/test` (including `cargo test --test integration inspect` and full suite)
- `bin/vet`
- `bin/check-format`
