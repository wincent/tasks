# TASKS-346: Enforce crate-wide deny(unsafe_code) restricted strictly to src/sys and test_common

Status: active
Topic: rust

## Description

## Description

Once TASKS-343 (removing `unsafe` from `src/state.rs`), the `src/sys` centralization task, and the `tests/common/mod.rs` consolidation task have merged, enforce the centralized `unsafe` boundary mechanically at compile time so `unsafe` cannot creep back into business logic or CLI modules.

## Scope & Required Changes

- **Enforce `unsafe_code` lints at crate roots**:
  - Add `#![forbid(unsafe_code)]` to `src/main.rs`.
  - Add `#![deny(unsafe_code)]` to `src/lib.rs`, with `#[allow(unsafe_code)]` placed strictly on `mod sys;` (and `#[cfg(test)] #[allow(unsafe_code)] mod test_common;`).
  - If `DetachedReadyReporter::from_raw_fd_validated` remains a `pub unsafe fn` in `src/cli/workflow.rs` (called from `cmd_run_detached` in `src/cli/mod.rs`), either expose it directly through `sys` or keep a minimal, documented function-level `#[allow(unsafe_code)]` solely on that single `unsafe` call boundary (with zero other `#[allow(unsafe_code)]` anywhere in `src/`).
- **Clear remaining `#[cfg(test)]` `unsafe` in unit test modules**:
  - Replace inline `unsafe` blocks in `src/lib.rs`, `src/state.rs`, `src/process.rs`, and `src/cli/workflow.rs` unit tests with safe helpers from `crate::sys` or `crate::test_common` (such as `fd_has_cloexec`, `send_signal`, `pid_alive`, `raise_signal`, `configure_new_session`, or `test_common` PTY/FD inspection helpers) so unit test modules outside `src/sys` also compile cleanly under `#![deny(unsafe_code)]`.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Confirm via `rg 'allow\(unsafe_code\)|unsafe\b' src/` that every `unsafe` block and `allow(unsafe_code)` in the crate is strictly accounted for in `src/sys` (and `test_common` under `#[cfg(test)]`).
