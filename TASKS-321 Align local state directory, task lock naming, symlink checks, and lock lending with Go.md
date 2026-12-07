# TASKS-321: Align local state directory, task lock naming, symlink checks, and lock lending with Go

Status: merged
Topic: rust

## Description

Bring Rust's local runtime state directory and locking primitives into full parity and interoperability with the Go baseline (`main` @ `6a04a0e`).

## Scope & Required Changes

- **State directory path (`src/state.rs:499`)**: Change `repo_state_dir` from `<common_dir>/tasks-state` to `<common_dir>/tasks` (matching Go `internal/cli/worktrees.go:347-349`) so `claim-<N>.json`, `checkout-<hash>.json`, `run-<N>.lock`, `merge.lock`, `ledger.json`, `run-<N>.log`, and editor drafts interoperate seamlessly between Go and Rust binaries. Update stale comments (such as `src/cli/workflow.rs:2179`).
- **Symlink hardening (`src/state.rs`)**: Validate `<common_dir>/tasks` with `symlink_metadata` before creating or opening state files/locks, failing closed with `task state must be a real directory` when the state directory is a symlink or non-directory (matching Go `internal/cli/worktrees.go:333-349`) instead of following symlinks through `fs::create_dir_all`.
- **Task lock filenames (`src/cli/workflow.rs:3658-3662` and callers)**: Replace hardcoded `task-<N>.lock` with Go's `<prefix_lower>-<N>.lock` naming, using `task-run-<N>.lock` when the repository prefix is `RUN` (matching Go `internal/cli/worktrees.go:351-359`).
- **Busy lock diagnostics (`src/cli/mod.rs:1046`, `src/cli/workflow.rs`)**: Format busy task lock errors as `<ID> already has a running agent or task operation` (appending `: <worktree>` when a saved checkout is known, matching Go `internal/cli/worktrees.go:365-382`) instead of `task <N> is locked: task operation is already running`.
- **Lock lending for child/process-group inheritance (`src/state.rs:157-164`)**: Add `StateLock::lend()` (duplicating the flock file descriptor without `O_CLOEXEC` and skipping `LOCK_UN` on parent drop once lent, matching Go `internal/state/lock.go:130-174`) so child processes spawned by `tasks sh`, `tasks pi`, and `tasks run` inherit exclusive/shared locks across launcher death (`SIGKILL`) or backgrounded grandchildren.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add unit/integration tests covering `<common_dir>/tasks` layout, symlinked state-dir rejection, `<prefix_lower>-<N>.lock` and `RUN` collision guard (`task-run-<N>.lock`), busy error formatting, and `StateLock::lend()` persistence across parent exit/drop.

## Merged (2026-12-07T09:14:46Z)

Merged into `rust` at `8fbec8355a0884daf493618cc019122fbea99c9c`.
