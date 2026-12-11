# TASKS-451: Use try_reference_exact for default_target_branch in TaskStore::open and ensure_checkout_locked

Status: active

## Description

Optional follow-up from the v0.12.0 release readiness sweep at `HEAD` `7fadab17d83e5b695222b93bc1fa0b861477c2ef` (aligning with `TASKS-419` / commit `5d45018`).

## Problem

`TaskStore::open` (`src/store/bootstrap.rs:101`) and `TaskStore::ensure_checkout_locked` (`src/store/bootstrap.rs:150`) look up `refs/heads/<default_target_branch>` with `if let Ok(target) = reference_exact(opened, &target_ref)` before calling `verify_history_independence`. Any non-`NotFound` error (such as an APFS casing mismatch or an unreadable ref) is silently collapsed into a missing branch, skipping the history-independence check until a later launch or merge command.

## Fix Approach

- Replace `if let Ok(target) = reference_exact(opened, &target_ref)` in `src/store/bootstrap.rs:101` and `src/store/bootstrap.rs:150` with `if let Some(target) = try_reference_exact(opened, &target_ref)?`, propagating casing mismatches and read errors fail-closed while still allowing repositories where `default_target_branch` does not exist yet.
- Add regression coverage in `tests/integration/store_listing_history.rs` (or `tests/integration/store_mutations.rs`) confirming missing `default_target_branch` still succeeds while casing mismatches or read errors fail closed.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
