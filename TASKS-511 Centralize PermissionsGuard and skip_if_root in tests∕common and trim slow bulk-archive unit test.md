# TASKS-511: Centralize PermissionsGuard and skip_if_root in tests/common and trim slow bulk-archive unit test

Status: merged

## Description

Split from `TASKS-492` (Findings 2, 6, and 7).

## Problem

1. **Slow unit test (`src/store/commit.rs:1494`)**: `store::commit::tests::bulk_archive_plan_and_move_round_trip_across_multiple_buckets` alone takes 4.81s out of 6.0-7.3s for `cargo test --lib` (~70% of the entire unit test suite wall time) by seeding, archiving, and unarchiving 250 tasks (~750 `F_FULLFSYNC` writes) even though none of `archive.rs`, `commit.rs`, or `scan.rs` has a batch-size threshold.
2. **Missing RAII `PermissionsGuard` (`TempDir` cleanup hazard)**: Four unit tests lock directories to `0o000`/`0o500` with raw `fs::set_permissions` and restore manually after `.unwrap()`/`assert!` (`src/safe_fs.rs:1820-1833`, `src/inspect.rs:1538-1544`, `src/inspect.rs:1598-1620`, `src/state.rs:980-982`), plus `tests/integration/discovery.rs:2188,2294`. A panic before manual restore leaks locked directories in `$TMPDIR`, violating `docs/adrs/0011-test-suite-architecture-and-isolation.md`.
3. **Inconsistent `is_root()` skip handling**: `tests/integration/inspect.rs:22` logs via a local `skip_if_root`, while `src/inspect.rs:1525,1562`, `tests/fixtures/mod.rs:2377`, `tests/integration/signing.rs:173`, `tests/integration/store_mutations.rs:68`, `src/cli/workflow/hooks.rs:278`, `src/cli/workflow/parallel.rs:1079`, `src/safe_fs.rs:1804`, and `src/state.rs:977` silently return or skip with no diagnostic.

## Fix Approach

- Move `PermissionsGuard` from `tests/fixtures/mod.rs:1954` into `tests/common/mod.rs` (alongside `PidGuard` and `ProcessGroupGuard`, re-exported via `tests/fixtures/mod.rs` and `src/lib.rs::test_common`), preserving `#![deny(unsafe_code)]` on `src/lib.rs`, `tests/integration.rs`, `tests/fixtures/mod.rs`, and `tests/state_bare_relative_paths.rs` per `docs/adrs/0014-unsafe-rust-posture.md`.
- Adopt `PermissionsGuard` at all five manual-chmod sites (`src/safe_fs.rs`, `src/inspect.rs`, `src/state.rs`, `tests/integration/discovery.rs`).
- Add a centralized `skip_if_root(check: &str) -> bool` helper in `tests/common/mod.rs` (re-exported via `tests/fixtures/mod.rs` and `crate::test_common`), remove the local copy in `tests/integration/inspect.rs:22`, and use it consistently across all root-skip sites listed above.
- In `src/store/commit.rs:1494`, reduce the fixture from 250 tasks to a small multi-entry set per bucket (e.g., `(1..=5).chain(1001..=1005).chain(2001..=2005)` — 15 tasks across 3 buckets) to preserve 100% of multi-bucket planning, directory creation, `BatchTicketReader`, `TreeLookupCache`, `DurableBatch`, and archive/unarchive coverage while cutting `cargo test --lib` wall time nearly in half.

## Verification

- `bin/test` (verify `cargo test --lib` runtime drop and full suite pass)
- `bin/vet`
- `bin/check-format`
