# TASKS-599: Add Rust policy checks in tests/policy.rs and bin/check-policy for ADR-0014 and ADR-0015 invariants

Status: blocked

## Description

### Problem

Several high-value structural invariants from ADR-0014, ADR-0015, and recent audits cannot be expressed by `rustc` or Clippy alone:

1. `#![deny(unsafe_code)]` does not stop a contributor or agent from adding `#[allow(unsafe_code)]` or `#[expect(unsafe_code)]` to a new module outside `src/sys/` and `tests/common/mod.rs`, or forgetting `#![deny(unsafe_code)]` on a new `tests/*.rs` integration crate root.
2. Clippy has no built-in check for per-module *production* line counts (excluding trailing `#[cfg(test)]` suites per ADR-0015), composition-root size budgets, or banning speculative `trait` definitions in `src/`.
3. Specific FFI and test-hygiene patterns we recently fixed — `.d_name.as_ptr()` reference UB over `libc::dirent`, uncast integer arguments to Linux `libc::syscall(...)`, and bare `assert!(open_fail_closed(...).is_err())` without checking the rejection reason — are not caught by Clippy.

### Desired behavior

- Implement the policy checker in pure Rust as a standalone integration test crate `tests/policy.rs` (starting with `#![deny(unsafe_code)]`, using only `std` with zero new dependencies, automatically formatted by `bin/format`, vetted by `bin/vet`, and executed on every `bin/test` and `bin/ci` run). Do **not** introduce Python or any other non-Rust/non-shell runtime (if resuming a worktree that had partial Python files, remove them).
- Add a thin executable POSIX `#!/bin/sh` wrapper `bin/check-policy` (`set -e`, `cd "$(dirname "$0")/.."`, `exec cargo test --test policy "$@"`) so developers and agents can run policy checks standalone in under a second, and document `bin/check-policy` in `AGENTS.md` alongside the other `bin/` check scripts.
- Build a small, accurate zero-dependency Rust source scanner in `tests/policy.rs` that lexes `//` line comments, nested `/* /* */ */` block comments, `"..."` / `b"..."` / `c"..."` strings, raw strings `r#"..."#`, and char literals so comments and string literals never cause false positives, and strips `#[cfg(test)]` items/modules accurately when computing production code metrics.
- Enforce the following deterministic policy tests across the repository (`env!("CARGO_MANIFEST_DIR")`):
  1. **ADR-0014 `unsafe_code` boundary**:
     - Every crate root (`src/lib.rs`, `src/main.rs`, `tests/fixtures/mod.rs`, and dynamically every `tests/*.rs` file including `tests/policy.rs`) must declare `#![deny(unsafe_code)]`.
     - `allow(unsafe_code` / `expect(unsafe_code` (ignoring comments/strings) may appear **only** at the exact allowlisted sites: `src/lib.rs` (2 sites: `mod sys` and `mod test_common`), `src/main.rs` (1 site: `adopt_inherited_ready_fd`), and `tests/integration.rs` (1 site: `mod common`).
     - `unsafe impl Send` / `unsafe impl Sync` may appear **only** on `PreparedExec` in `src/sys/process.rs`.
  2. **ADR-0014 FFI syntax hazards**:
     - Reject `.d_name.as_ptr()` anywhere in `src/` or `tests/` (directing authors to `(&raw const (*entry).d_name).cast::<libc::c_char>()`).
     - Inside `src/sys/`, inspect every `libc::syscall(` call and verify that every variadic argument after the first (syscall number) is either a pointer expression (e.g. `.as_ptr()`, `.cast()`, `&raw `) or explicitly widened with `as libc::c_long` or `as libc::c_ulong`.
  3. **ADR-0015 structural budgets**:
     - Compute *production* line count for every `.rs` file under `src/` (excluding inline `#[cfg(test)] mod ...` blocks and standalone test-only files like `src/sparse_merge/tests.rs`).
     - Cap normal production modules at **2,000 production lines**, with an explicit checked-in allowlist in `tests/policy.rs` for ADR-0015's intentional single-file trust-boundary modules (`src/discovery.rs` and `src/inspect.rs`, capped at **2,700 production lines** so they cannot silently balloon either).
     - Cap composition/dispatch roots (`src/main.rs`, `src/lib.rs`, `src/store/mod.rs`, `src/cli/mod.rs`, `src/cli/workflow/mod.rs`) at **650 production lines**.
     - Reject `trait ` definitions in production code under `src/` (excluding `#[cfg(test)]`) unless explicitly allowlisted (currently 0, enforcing ADR-0015's no-speculative-traits principle).
  4. **Test assertion hygiene**:
     - Reject bare `assert!(open_fail_closed(...).is_err())` in `tests/` (requiring tests to inspect the rejection reason via `.unwrap_err()`).
- Include focused `#[test]` self-tests inside `tests/policy.rs` exercising each rule on in-memory synthetic Rust snippets: both negative cases (ensuring each violation is caught with a clear file:line diagnostic) and positive edge cases (nested block comments, raw strings containing banned tokens, `#[cfg(test)]` blocks not inflating production line counts, both `#[allow(unsafe_code)]` and `#[expect(unsafe_code, reason = "...")]`).

### Invariants

- Must pass cleanly on the repository state both before and after TASKS-598 (`#[allow(...)]` -> `#[expect(..., reason = "...")]`, `too_many_lines <= 220`, `allow_attributes_without_reason`), with zero changes to Rust production logic or existing tests.
- Keep functions inside `tests/policy.rs` concise (well under 220 lines) so it complies cleanly with TASKS-598's `clippy::too_many_lines` lint.
- Zero new Cargo dependencies (`Cargo.toml` and `Cargo.lock` unchanged).

### Verification

- Run `bin/check-policy`, `bin/test`, `bin/vet`, and `bin/check-format`.
