# TASKS-601: Expand Clippy lints and clippy.toml disallowed methods for stronger shift-left checks

Status: merged

## Description

### Problem

Several high-signal Clippy lints and `clippy.toml` `disallowed-methods` rules are not yet enabled even though `HEAD` already satisfies almost all of them cleanly:

- Eleven zero-warning Clippy lints (`exit`, `mem_forget`, `dbg_macro`, `todo`, `unimplemented`, `panic_in_result_fn`, `empty_drop`, `rc_mutex`, `same_name_method`, `rest_pat_in_fully_bound_structs`, `suspicious_xor_used_as_pow`) protect against RAII `Drop`-guard bypasses, debug leftovers, and panics inside `Result` functions.
- `unwrap_in_result` currently has only 12 sites across `src/` (`src/cli/workflow/parallel.rs:172`, `src/history.rs:115-160`, `src/transactions.rs:42-434`) and zero in `tests/`.
- `std::env::set_current_dir` (process-global CWD mutation, ADR-0011) is used only in the dedicated single-test binary `tests/state_bare_relative_paths.rs`, and `libc::{execvp,execlp,system,popen}` (ADR-0008 / ADR-0014) are unused everywhere and can be banned mechanically.

### Desired behavior

- **Expand `[lints.clippy]` in `Cargo.toml`** by adding:
  - `exit = "warn"`
  - `mem_forget = "warn"`
  - `dbg_macro = "warn"`
  - `todo = "warn"`
  - `unimplemented = "warn"`
  - `panic_in_result_fn = "warn"`
  - `empty_drop = "warn"`
  - `rc_mutex = "warn"`
  - `same_name_method = "warn"`
  - `rest_pat_in_fully_bound_structs = "warn"`
  - `suspicious_xor_used_as_pow = "warn"`
  - `unwrap_in_result = "warn"`
- **Expand `disallowed-methods` in `clippy.toml`** (with clear `reason` and `replacement` strings):
  - `std::env::set_current_dir` (reason: mutating process-global CWD breaks parallel test isolation per ADR-0011; replacement: pass explicit `cwd` / directory paths or isolate in a dedicated single-test binary). Add narrow `#[expect(clippy::disallowed_methods, reason = "dedicated single-test binary per ADR-0011")]` annotations on the two calls in `tests/state_bare_relative_paths.rs` (`L17`, `L25`).
  - `libc::execvp`, `libc::execlp`, `libc::system`, and `libc::popen` (reason: disallowed by ADR-0008 / ADR-0014 to avoid `/bin/sh` fallbacks and PATH/shell execution surprises; replacement: `std::process::Command` or `sys::PreparedExec` / `execve`).
- **Resolve the 12 `unwrap_in_result` sites in `src/`** (`src/cli/workflow/parallel.rs:172`, `src/history.rs:115-160`, `src/transactions.rs:42-434`):
  - Note that `clippy::unwrap_in_result` flags both `.unwrap()` and `.expect()` inside `Result`-returning functions.
  - Prefer replacing each call with clean error propagation (`ok_or_else(...)` / `?` or `let Some(...) = ... else { return Err(...); }`) or restructuring the control flow so the `Option`/`Result` is never unwrapped (e.g., `if let` / direct construction). Only use a narrow `#[expect(clippy::unwrap_in_result, reason = "...")]` if an unwrap is strictly unavoidable and mathematically unreachable.

### Invariants

- Pure lint/hygiene hardening: zero new crate dependencies (`Cargo.lock` unchanged), zero behavioral regressions, and zero weakening of existing error messages or tests.

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
