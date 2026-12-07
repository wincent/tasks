# TASKS-347: Update ADR-0014 for centralized src/sys boundary, deny(unsafe_code), and PreparedExec Send/Sync carve-out

Status: active
Topic: rust

## Description

## Description

Update `docs/adrs/0014-unsafe-rust-posture.md` so the written policy matches the actual codebase state after `TASKS-334` through `TASKS-343` and the `src/sys` centralization work.

## Scope & Required Changes

- **Add `PreparedExec` carve-out in `docs/adrs/0014-unsafe-rust-posture.md`**:
  - Refine the blanket ban on manual `unsafe impl Send` / `unsafe impl Sync` to document the single narrow exception for immutable pre-built `execve` `argv`/`envp` pointer tables (`PreparedExec`), which must be constructed before `fork` to remain async-signal-safe inside `CommandExt::pre_exec` and own all backing `CString` heap allocations with safe field drop order.
- **Document the centralized boundary and compiler enforcement**:
  - Record that all production `unsafe` lives inside the dedicated internal `src/sys` module (enforced via crate-wide `#![deny(unsafe_code)]` in `src/lib.rs`, `#![forbid(unsafe_code)]` in `src/main.rs`, and `#[allow(unsafe_code)]` restricted strictly to `src/sys` and `test_common`).
  - Record that all integration-test `unsafe` lives exclusively in `tests/common/mod.rs`, enforced via `#![deny(unsafe_code)]` in every integration test file.
  - Update the MSRV note from `1.95` to `1.100.1` (aligned in `ba6bc44` / TASKS-342) where appropriate, while preserving historical context about APIs stabilized prior to our MSRV.

## Verification

- Run `bin/check-format` to verify unwrapped Markdown formatting and links.
