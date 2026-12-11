# TASKS-386: Consolidate integration test binaries into tests/integration.rs while keeping CWD-mutating test isolated

Status: merged

## Description

Split from `TASKS-361` (#4 binary consolidation portion) (Test suite audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`). Schedule last among test-suite tasks so it does not conflict with earlier test edits.

## References

- `tests/*.rs` (23 separate integration binaries)
- `tests/state_bare_relative_paths.rs` (mutates process CWD via `set_current_dir`; must remain its own binary)
- `tests/common/mod.rs` and `tests/fixtures/mod.rs`
- `docs/adrs/0011-test-suite-architecture-and-isolation.md`, `docs/adrs/0014-unsafe-rust-posture.md`

## Problem

`cargo test` links and runs 23 separate integration test binaries sequentially, paying ~0.55-0.65s of process startup overhead per binary (~13-14s total) and preventing tests in smaller binaries from running in parallel across CPU cores.

## Fix Approach

- Consolidate the 22 non-CWD-mutating integration test files into a single multi-module integration test binary (`tests/integration.rs` declaring `mod ...;` submodules under `tests/integration/`), preserving `#![deny(unsafe_code)]` at the top of `tests/integration.rs` (with `#[allow(unsafe_code)]` only on `mod common;`) and keeping `tests/common/mod.rs` and `tests/fixtures/mod.rs` intact.
- Keep `tests/state_bare_relative_paths.rs` as its own standalone integration test binary because it mutates process-global current working directory via `std::env::set_current_dir`.
- Fold `e2e_full_port::test_end_to_end_cli_full_lifecycle` into the consolidated harness so it no longer links as a separate binary.

## Verification

- `bin/test` (record before/after wall time and verify total passing test count matches pre-consolidation count)
- `bin/vet`
- `bin/check-format`
