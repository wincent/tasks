# TASKS-603: Expand rustc/Clippy lints, clippy.toml trust-boundary bans, and RAII must_use guards

Status: merged

## Description

### Problem

An audit on `HEAD` (`13e018c`) identified three sets of zero- or near-zero-noise Layer 1 compiler/Clippy guardrails that can enforce ADR-0008, ADR-0011, ADR-0014, and RAII lock/signal safety mechanically at compile time:

1. **Zero-warning `rustc` and Clippy lints missing from `Cargo.toml`**: `unsafe_code = "deny"` (closing future `tests/<name>/main.rs` / `src/bin/*` crate-root gaps at compile time), 6 `rustc` hygiene lints (`non_ascii_idents`, `meta_variable_misuse`, `unused_lifetimes`, `unused_macro_rules`, `redundant_lifetimes`, `unit_bindings`), and 26 Clippy safety/bug/output-boundary lints (including `print_stdout`, which enforces routing output through `CliContext::stdout` / `terminal::plain`).
2. **ADR-0008 / ADR-0011 / ADR-0014 `disallowed-methods` gaps in `clippy.toml`**: direct `gix::open*` / `gix::discover*` / `gix::ThreadSafeRepository::{open, discover*}` / `gix::config::File::from_path*` calls (bypassing `open_fail_closed`), FFI bypasses around banned `std` APIs (`libc::{setenv, unsetenv, putenv, chdir, fchdir, execv, execl, execle, fork, vfork}`) and non-reentrant static-buffer C calls (`libc::{localtime, gmtime, ctime, asctime, strerror}`), plus promoting `std::env::temp_dir` from `tests/policy.rs`'s token scan into type-checked `clippy.toml` enforcement.
3. **Missing `#[must_use]` on RAII guards**: zero types in `src/` currently carry `#[must_use]`, so `StateLock::try_exclusive(&path)?;` without binding the returned guard silently drops the lock immediately with no compiler warning.

### Desired behavior

- **Expand `[lints.rust]` in `Cargo.toml`**:
  - Add `unsafe_code = "deny"`, `non_ascii_idents = "warn"`, `meta_variable_misuse = "warn"`, `unused_lifetimes = "warn"`, `unused_macro_rules = "warn"`, `redundant_lifetimes = "warn"`, `unit_bindings = "warn"`.
- **Expand `[lints.clippy]` in `Cargo.toml`**:
  - Add `print_stdout = "warn"`, `ptr_cast_constness = "warn"`, `fn_to_numeric_cast_any = "warn"`, `as_underscore = "warn"`, `checked_conversions = "warn"`, `non_send_fields_in_send_ty = "warn"`, `significant_drop_in_scrutinee = "warn"`, `debug_assert_with_mut_call = "warn"`, `unchecked_time_subtraction = "warn"`, `read_zero_byte_vec = "warn"`, `path_ends_with_ext = "warn"`, `fallible_impl_from = "warn"`, `infinite_loop = "warn"`, `invalid_upcast_comparisons = "warn"`, `mismatching_type_param_order = "warn"`, `mut_mut = "warn"`, `mixed_read_write_in_expression = "warn"`, `mutex_atomic = "warn"`, `mutex_integer = "warn"`, `large_stack_arrays = "warn"`, `unnecessary_debug_formatting = "warn"`, `fn_params_excessive_bools = "warn"`, `needless_collect = "warn"`, `zero_sized_map_values = "warn"`, `rc_buffer = "warn"`, `clone_on_ref_ptr = "warn"`, `used_underscore_items = "warn"`.
  - Add `#[expect(clippy::print_stdout, reason = "Cargo build scripts communicate directives via stdout")]` on the `println!` loop in `build.rs:16`.
- **Expand `disallowed-methods` in `clippy.toml`** (with clear `reason` and `replacement` strings):
  - Ban ADR-0008 raw `gix` open/discover/config-path helpers: `gix::open`, `gix::open_opts`, `gix::discover`, `gix::discover_opts`, `gix::discover_with_environment_overrides`, `gix::discover_with_environment_overrides_opts`, `gix::open_with_environment_overrides`, `gix::ThreadSafeRepository::open`, `gix::ThreadSafeRepository::discover`, `gix::ThreadSafeRepository::discover_opts`, `gix::ThreadSafeRepository::open_with_environment_overrides`, `gix::config::File::from_path_no_includes`, `gix::config::File::from_paths_metadata`, and `gix::config::File::from_paths_metadata_buf` (replacement: `crate::discovery::open_fail_closed` or `parse_config_bytes_safe`). For the 3 test fixture sites (`tests/fixtures/mod.rs:1325`, `tests/fixtures/mod.rs:1860`, and `tests/integration/sparse_merge.rs:2083`), either switch them to `open_fail_closed` / `ThreadSafeRepository::open_opts(..., Options::isolated())` or annotate each with a narrow `#[expect(clippy::disallowed_methods, reason = "test-only plumbing helper seeding isolated TempDir repo")]`.
  - Ban `libc::setenv`, `libc::unsetenv`, `libc::putenv`, `libc::chdir`, `libc::fchdir`, `libc::execv`, `libc::execl`, `libc::execle`, `libc::fork`, `libc::vfork`, `libc::localtime`, `libc::gmtime`, `libc::ctime`, `libc::asctime`, and `libc::strerror` (all 0 calls on `HEAD`).
  - Ban `std::env::temp_dir` (reason: prefer explicit parent dirs or RAII `tempfile::TempDir` in tests; replacement: `tempfile::TempDir` in tests or `safe_fs::create_private_temp_dir` with explicit opt-out in production), adding narrow `#[expect(clippy::disallowed_methods, reason = "...")]` opt-outs strictly on the 2 production callers wrapped in `create_private_temp_dir`: `src/cli/workflow/merge.rs:548` and `src/signing.rs:625`.
- **Add `#[must_use = "..."]` to RAII guard types**:
  - Annotate `StateLock` (`src/state.rs:24`), `DurableBatch` (`src/state.rs`), `InteractiveSignalGuard` and `WatchSignals` (`src/sys/signal.rs`), `DirGuard` (`src/sys/fs.rs:320`), and `ErrnoGuard` (`src/sys/signal.rs:68`) with descriptive `#[must_use = "..."]` attributes so dropping any guard unbound triggers `unused_must_use`.

### Invariants

- Zero new crate dependencies (`Cargo.lock` unchanged) and zero runtime behavior changes.
- Keep `#![deny(unsafe_code)]` on crate roots as well (so `tests/policy.rs` continues to pass unchanged).

### Verification

- Run `bin/check-policy`, `bin/vet`, `bin/test`, and `bin/check-format`.
