# TASKS-364: Prevent unsound --ready-fd adoption through safe pub fn run_cli

Status: merged

## Description

Split from `TASKS-359` (Security audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/cli/mod.rs:202`, `src/cli/mod.rs:2414-2437` (`run_cli`, `cmd_run_detached`)
- `src/sys/process.rs:404-434` (`adopt_inherited_fd`)
- `src/main.rs`
- `docs/adrs/0014-unsafe-rust-posture.md`

## Problem

`pub fn tasks::cli::run_cli` is a safe public function that dispatches `"__run-detached"` to `cmd_run_detached`, which parses an arbitrary integer `--ready-fd >= 3` and calls `unsafe { crate::sys::adopt_inherited_fd(ready_fd) }`. The `// SAFETY:` comment at `src/cli/mod.rs:2430-2434` assumes `cmd_run_detached` runs at process startup before opening other descriptors, which is not enforced for in-process callers of safe `run_cli` (who can adopt, write JSON into, and double-close unrelated live descriptors such as `STOP_PIPE`/`WINCH_PIPE`). Additionally, `adopt_inherited_fd` does not verify that the inherited FD is a writable pipe/FIFO. This violates ADR-0014.

## Fix Approach

- Keep `--ready-fd` raw-FD adoption out of safe `pub fn run_cli`: reject numeric `--ready-fd` adoption when called via ordinary safe `run_cli`, and accept an already-owned `Option<std::fs::File>` on `CliContext` for in-process callers and tests.
- Confine `unsafe` adoption of an inherited `--ready-fd` strictly to the process-startup boundary (such as a dedicated startup `unsafe fn` called once from `src/main.rs` before opening other descriptors, updating `src/main.rs` and `docs/adrs/0014-unsafe-rust-posture.md` if the single documented `#[allow(unsafe_code)]` call site moves from `src/cli/mod.rs` to `src/main.rs`).
- In `adopt_inherited_fd` (or before wrapping), verify via `fstat` and `fcntl(F_GETFL)` that the descriptor is a FIFO/pipe (`is_fifo()`) open for writing (`O_WRONLY` or `O_RDWR`), failing closed otherwise without closing an unowned FD.
- Add regression tests verifying that safe `run_cli` rejects numeric `--ready-fd`, that in-process callers can supply an owned `File`, and that non-FIFO or read-only FDs are rejected.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
