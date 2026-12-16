# TASKS-599: Add bin/check-policy script to enforce ADR-0014 and ADR-0015 invariants in bin/ci

Status: blocked

## Description

### Problem

Several high-value structural invariants from ADR-0014, ADR-0015, and our recent audits cannot be expressed by `rustc` or Clippy alone:

1. `#![deny(unsafe_code)]` does not stop a contributor or agent from adding `#[allow(unsafe_code)]` or `#[expect(unsafe_code)]` to a new module outside `src/sys/` and `tests/common/mod.rs`.
2. Clippy has no built-in check for per-module *production* line counts (excluding trailing `#[cfg(test)]` suites per ADR-0015), composition-root size budgets, or banning speculative `trait` definitions in `src/`.
3. Specific FFI and test-hygiene patterns we recently fixed — `d_name.as_ptr()` reference UB over `libc::dirent`, uncast integer arguments to Linux `libc::syscall(...)`, and bare `assert!(open_fail_closed(...).is_err())` without checking the rejection reason — are not caught by Clippy.

### Desired behavior

- Create an executable repository script `bin/check-policy` (using `#!/usr/bin/env python3` with Python stdlib only — zero third-party packages — so it lexes Rust comments, strings, raw strings, and `#[cfg(test)]` modules accurately without fragile shell regexes, and works identically on macOS and `ubuntu-26.04` CI).
- Enforce the following deterministic checks with clear file:line diagnostics and non-zero exit code on failure:
  1. **ADR-0014 `unsafe_code` boundary**:
     - Verify every crate root (`src/lib.rs`, `src/main.rs`, `tests/integration.rs`, `tests/state_bare_relative_paths.rs`, `tests/fixtures/mod.rs`) contains `#![deny(unsafe_code)]`.
     - Verify `allow(unsafe_code` / `expect(unsafe_code` appears **only** at the exact allowlisted locations: `src/lib.rs` (on `mod sys` and `mod test_common`), `src/main.rs` (on `adopt_inherited_ready_fd`), and `tests/integration.rs` (on `mod common`).
     - Verify `unsafe impl Send` / `unsafe impl Sync` appears **only** on `PreparedExec` in `src/sys/process.rs`.
  2. **ADR-0014 FFI syntax hazards**:
     - Reject `.d_name.as_ptr()` anywhere in `src/` or `tests/` (directing authors to `(&raw const (*entry).d_name).cast::<libc::c_char>()`).
     - Inside `src/sys/`, verify every `libc::syscall(` call passes non-pointer variadic arguments with explicit `as libc::c_long` or `as libc::c_ulong` casts (leaving the first syscall-number argument and pointer arguments like `.as_ptr()` valid).
  3. **ADR-0015 structural budgets**:
     - Compute *production* line count for every `.rs` file under `src/` (stripping inline `#[cfg(test)] mod ...` blocks and standalone `tests.rs` files such as `src/sparse_merge/tests.rs`).
     - Cap normal production modules at **2,000 production lines**, with an explicit small allowlist in `bin/check-policy` for ADR-0015's intentional single-file trust-boundary modules (`src/discovery.rs` and `src/inspect.rs`, capped at e.g. `2,700` production lines so they cannot silently balloon either).
     - Cap composition/dispatch roots (`src/main.rs`, `src/lib.rs`, `src/store/mod.rs`, `src/cli/mod.rs`, `src/cli/workflow/mod.rs`) at **650 production lines**.
     - Reject `trait ` definitions in production code under `src/` (excluding `#[cfg(test)]`) unless explicitly allowlisted (currently 0, enforcing ADR-0015's no-speculative-traits principle).
  4. **Test assertion hygiene**:
     - Reject bare `assert!(open_fail_closed(...).is_err())` in `tests/` (requiring callers to inspect the rejection reason via `.unwrap_err()`).
- Wire `bin/check-policy` into:
  - `bin/ci` (alongside `bin/vet`, `bin/check-changelog`, `bin/check-format`).
  - `.github/workflows/ci.yml` (add `- run: bin/check-policy` step).
  - `AGENTS.md` (mention `bin/check-policy` in the standard check scripts bullet).
- Add a fast self-test script `bin/test-policy` (or `--self-test` mode invoked from `bin/test-policy` / `bin/check-policy`) using temporary fixture snippets to verify each rule catches negative cases and accepts valid code (including Rust string/comment literals that mention banned tokens without triggering false positives). Wire the self-test into `bin/ci` and `.github/workflows/ci.yml` (or run it inside `bin/check-policy` if sub-100ms).

### Invariants

- Must pass on the current repository state (`HEAD`) with zero changes to Rust production or test logic.
- Must work cleanly both before and after `#[allow(...)]` -> `#[expect(...)]` migration (accepting either `allow(unsafe_code` or `expect(unsafe_code` at the exact allowlisted sites).
- Zero new Cargo or external tool dependencies (standard `python3` only).
- Fast execution (<1 second total).

### Verification

- Run `bin/check-policy`, its self-tests, `bin/test`, `bin/vet`, and `bin/check-format`.
