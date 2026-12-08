# TASKS-368: Apply permissions on temp FDs in atomic writes and restrict Pi session file permissions

Status: merged

## Description

Split from `TASKS-359` (#4 `src/store/mod.rs` portion, and #5) (Security audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/state.rs:469-490` (`atomic_write`)
- `src/store/mod.rs:2498-2505` (`TaskStore::sync_checked_out_worktree_spec`)
- `src/cli/workflow.rs:5124-5145` (`prepare_pi_session`)

## Problem

1. `TaskStore::sync_checked_out_worktree_spec` (`src/store/mod.rs:2498-2505`) updates existing files with `atomic_write(&full, u.bytes)` followed by path-based `fs::set_permissions(&full, fs::Permissions::from_mode(mode))`, which calls `chmod(2)` by path and follows symlinks on a swap race (unlike `install_alias_rename` and `write_worktree_file`).
2. `prepare_pi_session` (`src/cli/workflow.rs:5124-5145`) creates `sessions_dir` with `fs::create_dir_all` (default umask `0o755`) and initializes `<uuid>.jsonl` with `atomic_write` (default umask `0o644`), leaving Pi session transcripts world-readable unlike `0o600` run logs, locks, drafts, and signing temp files.

## Fix Approach

- Add an `atomic_write_with_mode` helper in `src/state.rs` (sharing the implementation with `atomic_write`) that applies the requested Unix mode on the open temp file descriptor via `File::set_permissions` (or `OpenOptionsExt::mode`) before `fs::rename`.
- Update `TaskStore::sync_checked_out_worktree_spec` to use `atomic_write_with_mode` and delete the post-rename path-based `fs::set_permissions(&full, ...)`.
- Update `prepare_pi_session` to create the leaf `sessions_dir` with `0o700` (via `DirBuilderExt::mode(0o700)`) and initialize new `<uuid>.jsonl` session files with `0o600` (via `safe_fs::write_private_new_file` or `atomic_write_with_mode(..., 0o600)`).
- Add regression tests checking executable-bit preservation without post-rename `chmod` and verifying `0o600` file / `0o700` leaf directory modes on newly created Pi session files.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
