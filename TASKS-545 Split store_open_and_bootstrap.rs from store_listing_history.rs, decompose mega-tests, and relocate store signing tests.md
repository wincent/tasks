# TASKS-545: Split store_open_and_bootstrap.rs from store_listing_history.rs, decompose mega-tests, and relocate store signing tests

Status: merged

## Description

## Problem

`tests/integration/store_listing_history.rs` (1,422 lines) and `tests/integration/merge_signing_and_sync.rs:666-931` have mixed domain ownership, serialized multi-`TempDir` mega-tests, and a wasted-setup case-insensitive FS skip:

- `tests/integration/store_listing_history.rs` mixes 548 lines of `TaskStore::open` / `ensure_checkout` / history-independence validation (`lines 27-158, 1033-1422`) with listing, `check`, `show`, and batched `updated:` history queries.
- `open_validates_tasks_checkout_symbolic_target_and_non_regular_config` (`lines 27-158`) serializes 7 independent `TempDir` repo setups (1.53s); `open_and_ensure_checkout_allow_missing_default_target_and_reject_ref_errors_and_casing_mismatch` (`lines 1297-1422`) serializes 4 independent `TempDir` setups, and its final block (`lines 1394-1421`) initializes a full repo before silently skipping all assertions on case-sensitive Linux when `!is_case_insensitive_fs(...)`.
- `tests/integration/merge_signing_and_sync.rs:666-931` (`create_tasks_commit_resolves_relative_signers_and_keys_in_common_dir`, 266 lines, 1.79s) tests `TaskStore` commit signing (`init`/`create`/`comment`) across 3 sequential signer configurations rather than merge signing or worktree sync.

## Fix Approach

- Split `TaskStore::open` / `ensure_checkout` / history-independence tests out of `tests/integration/store_listing_history.rs` into a new `tests/integration/store_open_and_bootstrap.rs` module registered in `tests/integration.rs` (preserving single-binary consolidation and `#![deny(unsafe_code)]`).
- Split the 7-repo and 4-repo multi-`TempDir` tests into individual focused `#[test]` functions so `cargo test` schedules them in parallel.
- In the case-insensitive FS ref-casing test (`store_listing_history.rs:1394-1421`), check `is_case_insensitive_fs(tmp.path())` before creating the throwaway repo and log a skip diagnostic consistent with `skip_if_root`.
- Relocate `create_tasks_commit_resolves_relative_signers_and_keys_in_common_dir` out of `tests/integration/merge_signing_and_sync.rs` into `tests/integration/store_open_and_bootstrap.rs` (or `tests/integration/signing.rs`) and split its 3 independent signer scenarios (OpenPGP prospective+checked-out, SSH explicit `user.signingKey`, SSH `defaultKeyCommand`) into separate `#[test]` functions.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
