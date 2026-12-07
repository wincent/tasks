# TASKS-337: Fix double-close and unchecked dup in PTY tests and consolidate test PTY/FIFO helpers

Status: merged
Topic: rust

## Description

## Description

Audit of `unsafe` on `rust` (`ca93c1f`) found a live double-close bug, unchecked `libc::dup` calls passed into `from_raw_fd`, immutable-to-mutable pointer casts, and heavy copy-pasting of raw `openpty`/`mkfifo` boilerplate across 10 integration test files.

## Scope & Required Changes

- **Fix live double-close in `tests/presentation_parity.rs`**:
  - `Stdio::from_raw_fd(slave)` takes ownership of `slave` and closes it when `drop(cmd)` runs, after which `unsafe { libc::close(slave); }` closes the same FD number a second time. Remove the duplicate `close` and manage `slave` through a single RAII `File`/`OwnedFd` plus safe `.try_clone()`.
- **Fix unchecked `libc::dup` passed to `from_raw_fd`**:
  - In `tests/presentation_parity.rs` and `tests/pi_launcher_workflows.rs`, replace `Stdio::from_raw_fd(libc::dup(slave))` (which causes UB/panic if `dup` returns `-1`) with a single `File::from_raw_fd(slave)` + safe `.try_clone()`.
- **Fix `&ws as *const _ as *mut _` casts**:
  - In `tests/parallel_parity.rs` and `tests/status_parity.rs`, bind `let mut ws` and pass `&mut ws` to `libc::openpty` instead of casting an immutable reference to `*mut libc::winsize`.
- **Consolidate PTY and FIFO test helpers**:
  - Extract shared test helper module(s) (e.g. under `tests/common/`) for PTY creation (with `FD_CLOEXEC`, optional `winsize`, optional `ONLCR` disabling, returning RAII `File`s) and FIFO creation (`CString::new` + `libc::mkfifo`) so raw FD lifecycle and error checks are centralized instead of duplicated across `tests/` and unit tests.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
