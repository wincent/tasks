# TASKS-335: Fix DetachedReadyReporter::from_raw_fd soundness and --ready-fd adoption order

Status: merged
Topic: rust

## Description

## Description

Audit of `unsafe` on `rust` (`ca93c1f`) identified an unsound safe public API in `src/cli/workflow.rs` and an FD-adoption ordering hazard in `src/cli/mod.rs`.

## Scope & Required Changes

- **Remove unsound safe `from_raw_fd` wrapper (`src/cli/workflow.rs`)**:
  - `DetachedReadyReporter::from_raw_fd(fd: i32, log_path: String)` is currently a safe `pub fn` in the `tasks` library crate that unconditionally calls `unsafe { fs::File::from_raw_fd(fd) }`.
  - Calling it with `-1` violates `OwnedFd`'s validity niche (UB/panic), and calling it with any borrowed or already-owned FD causes an I/O-safety double-close.
  - Either make `from_raw_fd` an `unsafe fn` with explicit `# Safety` documentation, or replace it with a safe constructor taking `OwnedFd` / `fs::File`.
- **Adopt `--ready-fd` before opening the repository (`src/cli/mod.rs`)**:
  - In `cmd_run_detached`, `open_repo` and `TaskStore::open` currently run before `ready_fd` is adopted. If the internal detached command is invoked manually with an uninherited `--ready-fd >= 3`, repository discovery can open that FD number in the meantime and `DetachedReadyReporter` will steal and close an unrelated file descriptor.
  - Validate that `ready_fd` is already open (e.g. via `fcntl(ready_fd, F_GETFD)`) and adopt it into an owned `File` / `DetachedReadyReporter` before calling `open_repo` / `TaskStore::open`, failing closed with a clear error if the descriptor is invalid.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add tests verifying that invoking the detached command with a closed/uninherited `--ready-fd` fails cleanly without stealing descriptors opened during repository discovery, and that normal `tasks run --background` / detached launch continues to report readiness cleanly.
