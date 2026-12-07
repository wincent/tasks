# TASKS-344: Centralize remaining integration-test unsafe helpers into tests/common/mod.rs and deny unsafe_code in test files

Status: active
Topic: rust

## Description

## Description

A final sweep of `unsafe` on `rust` (`850cf4c`) showed that while PTY and FIFO helpers are now centralized in `tests/common/mod.rs`, 29 inline `unsafe` blocks remain scattered across 9 integration test files (28 `libc::kill` calls, including 4 duplicated `PidGuard`/`ProcessGroupGuard` and `pid_alive` helpers, plus 1 `libc::geteuid()` call in `tests/hardening_regressions.rs`).

## Scope & Required Changes

- **Move process-signaling and privilege helpers into `tests/common/mod.rs`**:
  - Add centralized, documented helpers to `tests/common/mod.rs`: `send_signal(pid, sig)`, `kill_process_group(pgid, sig)`, `pid_alive(pid)`, `pgid_alive(pgid)`, `is_root()` (`libc::geteuid() == 0`), `fd_has_cloexec(fd)` (for FD-flag assertions in tests), and shared `PidGuard` / `ProcessGroupGuard` RAII drop guards.
  - Replace all 29 scattered inline `unsafe` blocks across `tests/checkout_worktree_sh_parity.rs`, `tests/pi_launcher_workflows.rs`, `tests/show_glow.rs`, `tests/parallel_parity.rs`, `tests/output_parity.rs`, `tests/state_locking_parity.rs`, `tests/launch_lifecycle_parity.rs`, `tests/status_parity.rs`, and `tests/hardening_regressions.rs` with calls to `common::*`.
- **Enforce `deny(unsafe_code)` in integration test files**:
  - Add `#![deny(unsafe_code)]` at the top of each integration test file under `tests/` (with `#[allow(unsafe_code)] mod common;` on files that include `tests/common/mod.rs`, since `#![forbid(unsafe_code)]` cannot be overridden for an inline `mod common`), ensuring all integration-test `unsafe` stays confined to `tests/common/mod.rs`.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Confirm via `rg '\bunsafe\b' tests/` that every `unsafe` block under `tests/` lives exclusively in `tests/common/mod.rs`.
