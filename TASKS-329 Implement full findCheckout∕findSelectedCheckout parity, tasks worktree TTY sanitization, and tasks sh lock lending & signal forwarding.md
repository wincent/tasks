# TASKS-329: Implement full findCheckout/findSelectedCheckout parity, tasks worktree TTY sanitization, and tasks sh lock lending & signal forwarding

Status: merged
Topic: rust

## Description

Bring shared checkout resolution (`find_task_worktree` / `--worktree` validation), `tasks worktree`, `tasks sh`, and interactive process execution (`src/process.rs`) into full parity with Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **Shared `findCheckout` / `findSelectedCheckout` (`src/cli/workflow.rs:285-395`)**:
  - Inspect the non-bare primary checkout alongside linked worktrees (`list_worktrees`) so tasks checked out on `task/<prefix>-<n>` in the primary worktree are detected everywhere (`worktree`, `sh`, `merge`, `pi`, `run`).
  - Implement strict `--worktree PATH` validation: reject empty `--worktree=`, resolve symlinks to canonical absolute paths, verify the path is a registered worktree (or primary checkout where permitted; reject primary checkouts and checkouts outside the repo container for `pi`/`run`), verify membership in `opened.common_dir`, and verify it is checked out to a branch for task `N`.
  - Load and validate `claim-<N>.json`: validate absolute `worktree`/`session_file` paths, fail closed on corrupt JSON, fail closed if the saved checkout switched off the task branch (`saved checkout <path> is no longer on a <ID> branch; switch back or use \`--worktree PATH\``) or became an invalid worktree registration (`saved checkout <path> is invalid: ...`).
  - Prefer the caller's checkout; use the saved checkout to disambiguate multiple checkouts; error with `multiple checkouts for <ID>; use \`--worktree PATH\` or run from the intended checkout` when >1 ambiguous checkouts remain.
  - Propagate `open_fail_closed` and `read_head` errors on linked worktrees (e.g. `HEAD` pointing to a non-branch ref or deleted `.git` file) instead of swallowing them with `if let Ok`.
- **`tasks worktree` fixes (`src/cli/mod.rs:1219-1230`)**:
  - Use the new `findCheckout` logic and relaxed task lookup (`read_for_display`) so tasks with invalid `Status:` still resolve.
  - Sanitize TTY stdout with `terminal::without_controls(&terminal::plain(&rel_str))` so ANSI escape sequences and C0 controls (like BEL `\x07`) in worktree paths are stripped on TTYs.
- **`tasks sh` & `src/process.rs` fixes (`src/cli/mod.rs:1237-1285`, `src/process.rs:189-265`)**:
  - Validate `--worktree` via `findSelectedCheckout` before spawning.
  - Lend the shared checkout-use flock fd (`StateLock::lend()`) to the child process so `SIGKILL` of `tasks sh` or backgrounded grandchildren keep protecting the worktree from `tasks cleanup --apply`.
  - Forward `SIGINT`/`SIGTERM` to the running interactive child (with 1s escalation to `SIGKILL`), wait for exit, and reset signal disposition + `libc::raise(sig)` so parent exit status is `WIFSIGNALED` (also apply signal re-raising for `CommandError::Interrupted(sig)` in `src/cli/mod.rs:254`).
  - Prevent `execvp` `/bin/sh` fallback on `ENOEXEC` (invalid binary executable), align spawn-failure exit codes (`127`, matching Go `internal/process/process.go:59-61`), and format POSIX signal names on stderr (`terminated`, `killed`, `interrupt`, `abort trap`, `user defined signal 1`, etc.).

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add integration tests covering primary checkout detection, ambiguous checkouts with & without `claim-N.json`, switched/invalid saved checkouts, corrupt `HEAD`/missing `.git` fail-closed errors, `worktree` TTY ANSI/BEL stripping, `sh --worktree` rejection of arbitrary/wrong-task/primary/nonexistent paths, `sh` shared lock survival across `SIGKILL` and background child, `sh` `SIGTERM` forwarding to child, and `ENOEXEC` / signal name formatting.

## Merged (2026-12-07T12:03:54Z)

Merged into `rust` at `ae26e04f85354bf504e83544bb451c786838081a`.
