# TASKS-598: Enforce stricter rustc and Clippy safety, complexity, and disallowed-API lints

Status: active

## Description

### Problem

`Cargo.toml` currently configures only `collapsible_if = "allow"` and `undocumented_unsafe_blocks = "warn"`, and there is no `clippy.toml`. As a result, ADR-0014 safety rules (`# Safety` docs on `unsafe fn`, banned `transmute`/`set_var`/redundant `libc` wrappers, raw-pointer coercion hygiene), ADR-0015 function-size ceilings, and `#[expect(..., reason = "...")]` discipline against stale or unexplained suppressions are not enforced mechanically by `bin/vet`.

### Desired behavior

- **Expand lint configuration in `Cargo.toml`**:
  - Add `[lints.rust]`:
    - `unsafe_op_in_unsafe_fn = "warn"`
    - `raw_borrows_via_references = "warn"`
    - `ffi_unwind_calls = "warn"`
  - Expand `[lints.clippy]` (keeping `collapsible_if = "allow"` and `undocumented_unsafe_blocks = "warn"`):
    - `missing_safety_doc = "warn"`
    - `unnecessary_safety_doc = "warn"`
    - `unnecessary_safety_comment = "warn"`
    - `ptr_as_ptr = "warn"`
    - `borrow_as_ptr = "warn"`
    - `ref_as_ptr = "warn"`
    - `cast_ptr_alignment = "warn"`
    - `allow_attributes = "warn"`
    - `allow_attributes_without_reason = "warn"`
    - `too_many_lines = "warn"`
- **Add `clippy.toml` at the repository root**:
  - Set `too-many-lines-threshold = 220` (aligning with ADR-0015's ~50-200 line function guideline and catching oversized `#[test]` functions per `AGENTS.md`).
  - Configure `disallowed-methods` with clear `reason` and `replacement` strings enforcing ADR-0014 and ADR-0011:
    - `std::mem::transmute` and `std::mem::transmute_copy`
    - `std::env::set_var` and `std::env::remove_var`
    - `libc::flock` (replacement: `std::fs::File::try_lock` / `try_lock_shared` / `unlock`)
    - `libc::pipe` (replacement: `std::io::pipe`)
    - `libc::isatty` (replacement: `std::io::IsTerminal`)
    - `libc::dup` (replacement: `OwnedFd::try_clone` / `File::try_clone`)
    - `libc::open` (replacement: `std::fs::OpenOptions` / `OpenOptionsExt`, with a single narrow `#[expect(clippy::disallowed_methods, reason = "...")]` on `src/sys/fs.rs:open_dir_search` for `O_PATH`/`O_SEARCH` per ADR-0014)
  - Do **not** disallow `gix::objs::compute_hash` (legitimately used for Git blob hashing in `src/store/commit.rs` and `src/sparse_merge/`).
- **Update existing code to satisfy the new lints cleanly**:
  - Convert implicit `&`/`&mut` coercions to raw pointers in `src/sys/` and `tests/common/mod.rs` (e.g., `libc::sigemptyset(&mut sa.sa_mask)` and `&byte as *const u8`) to explicit `&raw const` / `&raw mut` expressions.
  - Convert unconditional `#[allow(...)]` attributes across `src/` and `tests/` to `#[expect(..., reason = "...")]` with concise, truthful reasons (so `unfulfilled_lint_expectations` automatically catches stale suppressions in the future).
  - **Cross-platform / shared-module trap**: For lints that only fire on *some* targets or compilation units — specifically `clippy::unnecessary_cast` / `clippy::useless_conversion` in `src/sys/fs.rs` and `src/sys/mod.rs` (including the `#[cfg(target_os = "linux")]` `SYS_renameat2` block) and `#![allow(dead_code)]` in `tests/common/mod.rs` (shared across unit and integration crates) — do **not** blindly replace `#[allow(...)]` with `#[expect(...)]`, which would fail with `unfulfilled_lint_expectations` on platforms/targets where the lint does not trigger. Instead, keep `#[allow(..., reason = "...")]` paired with `#[expect(clippy::allow_attributes, reason = "...")]` (which is always fulfilled on every platform).
  - Add `#[expect(clippy::too_many_lines, reason = "...")]` to the few intentional outliers above 220 lines (such as `all_commands` in `src/cli/args.rs`, `open_fail_closed_inner` in `src/discovery.rs`, and `status_and_index_audit_inner` in `src/inspect.rs`, plus any remaining test or parser function above 220 lines — or decompose an oversized test cleanly if trivial and clearly better).

### Invariants

- Pure lint/hygiene change: zero behavioral changes, zero new crate dependencies (`Cargo.lock` unchanged), and no widening of `unsafe_code` scope.
- Every `#[expect]` / `#[allow]` suppression must compile cleanly under `cargo clippy --all-targets -- -D warnings` on both macOS and Linux (including `#[cfg(target_os = "linux")]` branches).

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Confirm `bin/vet` catches a temporary violation of `disallowed-methods` or `allow_attributes_without_reason` if spot-checked, then revert any probe before committing.
