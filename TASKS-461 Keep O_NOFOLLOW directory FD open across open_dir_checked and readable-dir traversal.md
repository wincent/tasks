# TASKS-461: Keep O_NOFOLLOW directory FD open across open_dir_checked and readable-dir traversal

Status: active

## Description

Source: `TASKS-454` (Security Finding 3).

## Problem

In `src/inspect.rs:639-713`, `open_dir_checked` opens `path` with `O_DIRECTORY | O_NONBLOCK | O_NOFOLLOW`, immediately drops the descriptor (`drop(dir)` at line 649), and then calls path-based `fs::symlink_metadata(path.join("."))` (line 651). `visit_readable_dir` (`src/inspect.rs:674`) then calls path-based `fs::read_dir(&full)` and recurses on raw paths, and `check_readable_path_directories` (`src/inspect.rs:550-633`) similarly checks `fs::symlink_metadata(&full)` before calling `open_dir_checked`. Swapping a worktree subdirectory to a symlink between checks bypasses `O_NOFOLLOW`, violating ADR-0008's no-symlink-TOCTOU invariant.

## Fix Approach

- Keep the opened directory `OwnedFd` alive across `open_dir_checked`, `visit_readable_dir`, and `check_readable_path_directories` in `src/inspect.rs`, reusing existing `src/sys/fs.rs` primitives (`openat_dir_nofollow` with `O_NONBLOCK` if not already set, `fstatat_nofollow(&dir_fd, c".")` to verify `+x` traversal on the opened FD, and `read_dir_entry_names(&dir_fd)`).
- Keep all `unsafe` confined to `src/sys/fs.rs` per ADR-0014 and preserve existing unreadable-directory error messages and tests in `tests/integration/inspect.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
