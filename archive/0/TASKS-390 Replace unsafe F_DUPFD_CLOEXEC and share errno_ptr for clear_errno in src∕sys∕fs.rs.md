# TASKS-390: Replace unsafe F_DUPFD_CLOEXEC and share errno_ptr for clear_errno in src/sys/fs.rs

Status: merged

## Description

Follow-up from the final read-only audit review at `HEAD` `ab6f38f5c5f1f1e4357ff4fcc7668d37ed183367`.

## References

- `src/sys/fs.rs:209-227` (`clear_errno`, used by `dir_fd_is_empty` at `:261` and `read_dir_entry_names` at `:310`)
- `src/sys/fs.rs:283-289` (`read_dir_entry_names`)
- `src/sys/signal.rs:79-127` (`errno_ptr`)
- `docs/adrs/0014-unsafe-rust-posture.md`

## Problem

1. `read_dir_entry_names` duplicates `dir` using `unsafe { libc::fcntl(dir.as_fd().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) }`, violating ADR-0014's ban on using `unsafe` to reimplement descriptor duplication (`F_DUPFD_CLOEXEC`) already provided safely in `std` at MSRV `1.100.1`.
2. `clear_errno()` calls `libc::__error()` on `openbsd` and `netbsd` (which use `libc::__errno()`, breaking builds on those targets) and compiles to a silent no-op on `android`, `solaris`, `illumos`, `hurd`, `redox`, and `cygwin` (where a stale thread-local `errno` causes spurious `readdir` errors at end-of-directory), duplicating the complete platform `errno_ptr()` helper already implemented in `src/sys/signal.rs:79-127`.

## Fix Approach

- Replace the `unsafe` `fcntl(F_DUPFD_CLOEXEC)` call in `read_dir_entry_names` with safe `let dup_fd = dir.as_fd().try_clone_to_owned()?.into_raw_fd();` (with `std::os::fd::IntoRawFd`).
- Expose `pub(super) unsafe fn errno_ptr()` from `src/sys/signal.rs` (or move it to `src/sys/mod.rs`) and implement `clear_errno()` in `src/sys/fs.rs` via `unsafe { *super::signal::errno_ptr() = 0; }` (with a `// SAFETY:` comment), deleting the duplicate platform `#[cfg]` block.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
