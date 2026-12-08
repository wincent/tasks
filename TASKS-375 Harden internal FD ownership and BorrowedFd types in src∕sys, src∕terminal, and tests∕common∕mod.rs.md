# TASKS-375: Harden internal FD ownership and BorrowedFd types in src/sys, src/terminal, and tests/common/mod.rs

Status: active

## Description

Split from `TASKS-359` (#6) and `TASKS-362` (#13) (Security and Dead-code audits at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/sys/process.rs:228-250` (`configure_detached_child`)
- `src/sys/mod.rs:30-39` (`terminal_columns_fd`)
- `src/terminal.rs:3-5` (`columns_fd`)
- `src/cli/workflow.rs` (caller of `configure_detached_child`)
- `tests/common/mod.rs:300-310` (`fd_has_cloexec`), `tests/common/mod.rs:351,359,399` (`PidGuard::with_pids`, `PidGuard::extend`, `ProcessGroupGuard::pids`)

## Problem

Three minor ADR-0014 boundary rough edges weaken compile-time FD ownership enforcement, and three helper methods in `tests/common/mod.rs` are unused behind `#![allow(dead_code)]`:

1. `sys::configure_detached_child(cmd: &mut Command, inherit_fd: &impl AsFd)` captures `raw_fd` in a `pre_exec` closure while only borrowing `inherit_fd`, relying on a doc comment that the caller keeps `inherit_fd` alive until `cmd.spawn()` (compare `tests/common/mod.rs:319` `spawn_with_inherited_fd`).
2. `sys::terminal_columns_fd(fd: i32)` and `terminal::columns_fd(fd: i32)` pass raw `i32` across internal interfaces instead of `BorrowedFd<'_>`.
3. `tests/common/mod.rs:300` `fd_has_cloexec` accepts `&impl AsRawFd` instead of `&impl AsFd`.
4. `PidGuard::with_pids` (`line 351`), `PidGuard::extend` (`line 359`), and `ProcessGroupGuard::pids` (`line 399`) in `tests/common/mod.rs` have zero callers across `src/` and `tests/`.

## Fix Approach

- Replace `configure_detached_child` with `spawn_detached_child<T: AsFd>(mut cmd: Command, inherit_fd: T) -> io::Result<Child>` (dropping `inherit_fd` immediately after `cmd.spawn()`, mirroring `spawn_direct_execve` and `spawn_with_inherited_fd`), and update its caller in `src/cli/workflow.rs`.
- Change `terminal_columns_fd` and `columns_fd` to accept `BorrowedFd<'_>`, updating callers to pass `io::stdout().as_fd()` / `io::stderr().as_fd()`.
- Change `tests/common/mod.rs:fd_has_cloexec` to accept `&impl AsFd` and delete the three unused guard methods (`PidGuard::with_pids`, `PidGuard::extend`, `ProcessGroupGuard::pids`) while keeping `#![deny(unsafe_code)]` on all `tests/*.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
