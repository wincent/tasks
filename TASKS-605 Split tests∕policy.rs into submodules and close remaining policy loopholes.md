# TASKS-605: Split tests/policy.rs into submodules and close remaining policy loopholes

Status: active

## Description

### Problem

`tests/policy.rs` has grown to 4,115 lines (the largest file in the repository, exceeding ADR-0015's ~2,000-line read window and ADR-0006's 2,500-line test-file threshold), and an audit on `HEAD` identified concrete loopholes across its rules:

1. **Suppression-ratchet bypasses (`tests/policy.rs:3349`)**: `clippy::disallowed_methods` and `dead_code` are unratcheted, lint-group suppressions (`clippy::all`, `clippy::complexity`, `clippy::pedantic`, `clippy::restriction`, `clippy::nursery`, `clippy::suspicious`, `clippy::correctness`, `warnings`) bypass exact-name ratchets and restriction lints, and `build.rs` is omitted from the suppression scan.
2. **`Cargo.toml` feature & toolchain-pinning gaps (`tests/policy.rs:1953`)**: Rule 5 checks top-level crate names only — it does not verify that `gix` keeps `default-features = false` and stays within its 7-feature allowlist (ADR-0005 / ADR-0013), ignores dotted `dependencies.*` / `dev-dependencies.*` / `build-dependencies.*` keys outside `[dependencies]` tables (including `[target.<cfg>]`), and does not verify `Cargo.toml` `rust-version` matches `RUST_TOOLCHAIN` in `.github/workflows/ci.yml` and `.github/workflows/release.yml`.
3. **Token-scanner & reachability blind spots**:
   - `is_cfg_test_attribute` (`tests/policy.rs:416`) matches only exact `#[cfg(test)]`, missing compound gates like `#[cfg(all(test, target_os = "linux"))]`, and `find_standalone_cfg_test_files` (`tests/policy.rs:1529`) ignores `#[path = "..."]`.
   - `classify_src_module_reachability` (`tests/policy.rs:2663`) maps `pub(super)` / `pub(crate)` submodules inside a `pub mod` to `NonPub`, skipping re-exported `pub fn`s and inherent `pub fn`s inside them.
   - `policy_sys_syscall_variadic_args_widened` (`tests/policy.rs:3172`) omits `tests/common/mod.rs`, misses imported `syscall(...)`, and does not guard `libc::openat`'s 4th variadic `mode` argument (which is `u16` `mode_t` on macOS vs `u32` on Linux CI and requires explicit `as libc::c_uint` / `as libc::c_int` widening).
   - `policy_no_bare_open_fail_closed_is_err` (`tests/policy.rs:3232`) scans only `tests/`, omitting `src/` `#[cfg(test)]` unit tests.
   - `COMPOSITION_ROOTS` (`tests/policy.rs:1517`) omits `src/sparse_merge/mod.rs` and `src/sys/mod.rs`.

### Sequencing note

Run this task **after** the sibling Clippy/`clippy.toml` task (which promotes `std::env::temp_dir`, `gix::open*`, etc. into `clippy.toml` `disallowed-methods` and adds the corresponding `#[expect(clippy::disallowed_methods, ...)]` opt-outs) so the `DISALLOWED_METHODS_RATCHET` counts match `HEAD` immediately without double-editing.

### Desired behavior

- **Split `tests/policy.rs` into cohesive submodules**:
  - Keep `tests/policy.rs` as a thin `#![deny(unsafe_code)]` crate root declaring private submodules under `tests/policy/` (e.g., `lexer.rs`, `unsafe_rules.rs`, `structure.rs`, `cargo_deps.rs`, `test_hygiene.rs`) so every file stays well under ~1,000 lines while keeping `bin/check-policy` (`cargo test --test policy`) and its fast ~0.26s runtime unchanged.
- **Close suppression-ratchet bypasses**:
  - Include `build.rs` alongside `src/` and `tests/` in the suppression-ratchet scan.
  - Add exact self-pruning per-file ratchets for `clippy::disallowed_methods` and `dead_code` (recording every legitimate site present on `HEAD`, failing if any count increases or becomes stale).
  - Forbid lint-group suppressions (`clippy::all`, `clippy::complexity`, `clippy::pedantic`, `clippy::restriction`, `clippy::nursery`, `clippy::suspicious`, `clippy::correctness`, `warnings`) across `src/`, `tests/`, and `build.rs`.
- **Close `Cargo.toml` & toolchain-pinning gaps**:
  - Assert `gix` sets `default-features = false` and matches its exact self-pruning 7-feature allowlist (`sha1`, `sha256`, `basic`, `merge`, `status`, `encoding-legacy`, `encoding-asian`).
  - Detect dotted `dependencies.*`, `dev-dependencies.*`, and `build-dependencies.*` keys anywhere in `Cargo.toml` (including file root and `[target.<cfg>]` tables).
  - Add a policy test asserting `Cargo.toml`'s `rust-version` equals `RUST_TOOLCHAIN` in both `.github/workflows/ci.yml` and `.github/workflows/release.yml`.
- **Close scanner, FFI, reachability, and composition-root blind spots**:
  - Extend `is_cfg_test_attribute` to recognize compound `#[cfg(all(..., test, ...))]` gates recursively, and resolve `#[path = "..."]` in `find_standalone_cfg_test_files`.
  - Fix `classify_src_module_reachability` so `(ModuleReachability::PubReachable, ModVis::Private | ModVis::RestrictedPub)` maps to `PrivateSubmoduleOfPub` (not `NonPub`), verifying all existing crate-public `pub fn`s still pass.
  - Extend variadic FFI checks to scan `tests/common/mod.rs` as well as `src/sys/`, handle imported `syscall(...)`, and verify `libc::openat(..., flags, mode)`'s 4th variadic `mode` argument is explicitly widened (`as libc::c_uint` or `as libc::c_int`).
  - Scan `src/` `#[cfg(test)]` spans (in addition to `tests/`) in `policy_no_bare_open_fail_closed_is_err`.
  - Add `src/sparse_merge/mod.rs` and `src/sys/mod.rs` to `COMPOSITION_ROOTS` (so all `src/**/mod.rs` files share the 650-line root budget).
  - If `std::env::temp_dir` has already been promoted to `clippy.toml` `disallowed-methods` (with `DISALLOWED_METHODS_RATCHET` enforcing zero test opt-outs), prune the redundant token-level `policy_no_env_temp_dir_in_tests` rule; otherwise keep it until promotion lands.
- Add synthetic unit self-tests for every new or hardened rule (including comment/string non-matches and negative bypass cases).

### Invariants

- All submodules under `tests/policy/` remain zero-dependency Rust, `#![deny(unsafe_code)]`, and compliant with `bin/vet` (`too_many_lines = 220`).
- Zero changes to production behavior.

### Verification

- Run `bin/check-policy`, `bin/vet`, `bin/check-format`, and `bin/test`.
