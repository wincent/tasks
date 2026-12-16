# TASKS-606: Close final guardrail loopholes in clippy.toml, Cargo.toml, and tests/policy

Status: active

## Description

### Problem

A follow-up audit on `HEAD` (`9a0933d`) confirmed the guardrail suite is close to diminishing returns under ADR-0017, with four concrete remaining loopholes/high-ROI gaps (plus three small zero-noise polish items) worth closing in one final hardening pass:

1. **Lint-group bypasses in `tests/policy/test_hygiene.rs:241`**: `FORBIDDEN_LINT_GROUP_SUPPRESSIONS` omits `clippy::style`, `clippy::default`, `clippy::perf`, `clippy::cargo`, and `unused`. On Rust `1.100.1`, both `clippy::style` and `clippy::default` contain `clippy::disallowed_methods` (so `#[expect(clippy::style, reason = "...")]` bypasses all 42 `clippy.toml` bans and `DISALLOWED_METHODS_RATCHET`), and `unused` contains `dead_code` and `unused_must_use` (bypassing `DEAD_CODE_RATCHET` and `#[must_use]` RAII guard checks).
2. **11 unbanned `gix` open/config entrypoints in `clippy.toml:10`**: vendored `gix 0.91.0` / `gix-config 0.63.0` still expose `gix::ThreadSafeRepository::open_opts`, `gix::open::Options::{open, discover, discover_with_environment_overrides}`, `gix::ThreadSafeRepository::{discover_with_environment_overrides, discover_with_environment_overrides_opts}`, and `gix::config::File::{from_git_dir, from_globals, from_env, from_environment_overrides, from_bytes_owned}` without hitting `clippy.toml`'s ADR-0008 bans.
3. **3 `Cargo.toml` parser bypasses in `tests/policy/cargo_deps.rs:329`**: `classify_dep_path` misses Cargo's legacy underscore table aliases (`dev_dependencies`, `build_dependencies`), `record_dep_statement` validates only the TOML dependency key name while ignoring `package = "..."` renames, and `check_gix_features_allowlist` does not inspect `[features]` entries (e.g., `default = ["gix/max"]`).
4. **Unguarded production raw file I/O under ADR-0008 / ADR-0010**: outside `#[cfg(test)]`, `src/` currently has 0 calls to `fs::read`, `fs::read_to_string`, `fs::write`, and `File::create`, and only 4 calls to `File::open` (`src/safe_fs.rs:212` in `read_bounded_stream` plus 3 `File::open("/dev/urandom")` calls at `src/safe_fs.rs:269`, `src/cli/workflow/sessions.rs:357`, and `src/cli/workflow/worktrees.rs:95`). Because `tests/` has 1,400+ calls, this belongs in Layer 2 (`tests/policy/`) scoped strictly to production `src/`.

### Desired behavior

- **Seal `FORBIDDEN_LINT_GROUP_SUPPRESSIONS` (`tests/policy/test_hygiene.rs:241`)**:
  - Add `"clippy::style"`, `"clippy::default"`, `"clippy::perf"`, `"clippy::cargo"`, and `"unused"` to `FORBIDDEN_LINT_GROUP_SUPPRESSIONS` and cover them in `self_test_no_lint_group_suppressions`.
- **Close remaining ADR-0008 `gix` open/config bans (`clippy.toml`, `src/discovery.rs`, `tests/policy/test_hygiene.rs`)**:
  - Add the 11 missing entrypoints to `disallowed-methods` in `clippy.toml` with clear `reason` and `replacement` strings: `gix::ThreadSafeRepository::open_opts`, `gix::open::Options::open`, `gix::open::Options::discover`, `gix::open::Options::discover_with_environment_overrides`, `gix::ThreadSafeRepository::discover_with_environment_overrides`, `gix::ThreadSafeRepository::discover_with_environment_overrides_opts`, `gix::config::File::from_git_dir`, `gix::config::File::from_globals`, `gix::config::File::from_env`, `gix::config::File::from_environment_overrides`, and `gix::config::File::from_bytes_owned`.
  - Annotate the sole intentional preflighted call at `src/discovery.rs:2053` (`ThreadSafeRepository::open_opts`) with a narrow `#[expect(clippy::disallowed_methods, reason = "...")]` and update `DISALLOWED_METHODS_RATCHET` in `tests/policy/test_hygiene.rs` (note: the 3 test fixture sites at `tests/fixtures/mod.rs:1325`, `tests/fixtures/mod.rs:1862`, and `tests/integration/sparse_merge.rs:2083` already carry `#[expect(clippy::disallowed_methods, ...)]` or use `open_opts` and should remain tightly ratcheted).
- **Close the 3 `Cargo.toml` parser bypasses (`tests/policy/cargo_deps.rs`)**:
  - Recognize `dev_dependencies` and `build_dependencies` in `classify_dep_path`.
  - Validate the resolved crate name (`package = "..."` when present, otherwise the TOML key) in `record_dep_statement` so aliased rogue crates cannot hide behind an allowlisted key name.
  - Inspect `[features]` values in `Cargo.toml` so `gix/<feature>` references outside `[dependencies]` are validated against the exact `gix` feature allowlist.
  - Add synthetic self-tests in `tests/policy/cargo_deps.rs` covering all three bypasses.
- **Add Layer 2 production raw `fs` I/O policy rule (`tests/policy/`)**:
  - Reuse `cfg_test_byte_spans` and `find_standalone_cfg_test_files` to scan production code under `src/` (excluding `#[cfg(test)]` spans and standalone test-only modules) for `fs::read(`, `fs::read_to_string(`, `fs::write(`, `File::open(`, and `File::create(` (handling both `std::fs::...` / `fs::...` and `std::fs::File::...` / `File::...`).
  - Enforce an exact self-pruning per-file allowlist covering only the 4 legitimate `File::open` sites (`src/safe_fs.rs`: 2, `src/cli/workflow/sessions.rs`: 1, `src/cli/workflow/worktrees.rs`: 1) — or optionally centralize `/dev/urandom` reads in `src/safe_fs.rs` if cleaner (if left untouched, keep the exact 4-site allowlist) — and add synthetic self-tests.
- **Bundle 3 small zero-noise polish items**:
  - In `tests/policy/ffi_rules.rs:428`, scan the `tests/common` directory via `collect_rs_files(&root, "tests/common")` instead of hardcoding `"tests/common/mod.rs"`.
  - In `Cargo.toml` `[lints.clippy]`, enable the verified zero-warning safety/correctness lints: `as_pointer_underscore`, `should_panic_without_expect`, `ignore_without_reason`, `default_union_representation`, `unsafe_derive_deserialize`, `doc_broken_link`, `wildcard_dependencies`, `same_functions_in_if_condition`, `maybe_infinite_iter`, `manual_instant_elapsed`, `float_cmp`, `float_cmp_const`, `lossy_float_literal`.
  - Add `#[must_use = "..."]` to the public test RAII guards (`FifoWriter`, `PidGuard`, `ProcessGroupGuard`, `PermissionsGuard` in `tests/common/mod.rs`; `ChildGuard`, `SplitPtyChild` in `tests/fixtures/mod.rs`; `CwdGuard` in `tests/state_bare_relative_paths.rs:13`) and the 3 local production guards (`TaskLockGuard` in `src/cli/workflow/launch.rs:946`, `ProbeDirGuard` in `src/store/artifacts.rs:282` and `src/store/commit.rs:1123`).

### Invariants

- Zero new crate dependencies (`Cargo.lock` unchanged) and zero runtime behavior changes.
- All checks in `tests/policy/` remain zero-dependency Rust, `#![deny(unsafe_code)]`, sub-second via `bin/check-policy`, and compliant with `bin/vet`.

### Verification

- Run `bin/check-policy`, `bin/vet`, `bin/check-format`, and `bin/test`.
