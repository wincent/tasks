# TASKS-479: Decompose tests/integration/merge.rs, split slow mega-tests, and harden Phase 2 lock-retry checks

Status: merged

## Description

Source: `TASKS-456` (Test Suite Findings 3, 5, 6, and 7 for `merge.rs`).

## Problem

`tests/integration/merge.rs` (3,321 lines, 36 tests) is the largest test file in the repository, mixes four domains (core merge/concurrency, hooks, auto-removal guards, and signing/sync), contains the two slowest serial multi-repo mega-tests dominating the 56s integration suite (`publish_merge_phase2_coordinates_with_metadata_lock_and_external_store_ref_lock` at line 2831, 333 lines / 10.15s under load; `auto_removal_fails_closed_on_ticket_read_errors_and_pinned_refs` at line 2543, 219 lines / 10.55s under load), duplicates bare-layout and `Write` trigger helpers (`lines 1818, 2440, 2695`), and relies on a blind 50ms `std::thread::sleep` at line 3075 without checking child liveness.

## Fix Approach

- Split `tests/integration/merge.rs` into cohesive domain modules registered in `tests/integration.rs` (e.g., `merge.rs`, `merge_hooks.rs`, `merge_auto_removal.rs`).
- Split the two slowest multi-repo mega-tests (`merge.rs:2831` and `merge.rs:2543`) into focused per-scenario `#[test]` functions sharing module-local helpers so `cargo test` runs them in parallel with clear failure localization.
- Migrate inline bare-layout (`line 1818`) and `PreAutoRemoveWriter` / `LockingWriter` (`lines 2440, 2695`) onto the shared `fixtures::BareRepoWorktreesLayout` and `fixtures::TriggerWriter`.
- Replace the blind 50ms sleep at `merge.rs:3075` with a `ChildGuard::try_wait` liveness check before releasing `ext_lock` (and add a deterministic in-process test of the Phase 2 `RefTxError::Locked` retry loop if feasible without adding production complexity).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
