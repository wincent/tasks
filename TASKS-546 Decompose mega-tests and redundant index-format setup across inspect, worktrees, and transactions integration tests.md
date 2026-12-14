# TASKS-546: Decompose mega-tests and redundant index-format setup across inspect, worktrees, and transactions integration tests

Status: merged

## Description

## Problem

Several multi-section mega-tests, misplaced tests, and redundant repo setups remain across `tests/integration/inspect.rs`, `tests/integration/worktrees.rs`, and `tests/integration/transactions.rs`:

- `tests/integration/inspect.rs:522-631` (`validate_index_format_wired_into_inspect_sparse_merge_and_store`, 2.06s) builds 3 full Git repos + checked-out `TaskStore`s (~36 `git` subprocesses) in a loop over `(b"link", b"sdir", b"XXXX")` plus a 4th repo (lines 618-630) for live `--split-index` already covered by the immediately following test `validate_index_format_file_live_split_and_sparse_indexes` (`lines 633-706`).
- Oversized multi-section tests hurting failure localization and parallelism: `tests/integration/inspect.rs:1096-1406` (`status_and_index_audit_broad_pathspec_threshold_preserves_scoping_and_handles_unreadable_files`, 311 lines, 4 sections) and `1408-1634` (`status_and_path_dir_checks_preflight_case_variant_ancestors_under_ignorecase`, 227 lines, 5 sections); `tests/integration/worktrees.rs:1584-1816` (233 lines, 3 sections), `1950-2173` (224 lines, 4 sections), and `1125-1330` (206 lines, 5 sections).
- Misplaced tests: `tests/integration/inspect.rs:961-1095` (`remove_worktree_nested_repo_scan_skips_symlink_dirs_and_fails_closed_on_unreadable_dirs`) tests `remove_worktree` rather than `inspect` status/index audits, and `tests/integration/transactions.rs:943-1044` (`validate_index_format_bytes_and_edit_tree`) bundles `inspect::validate_index_format_bytes` with `transactions::edit_tree`.

## Fix Approach

- In `tests/integration/inspect.rs:522-631`, reuse one initialized repo across the 3 index-extension mutations (`link`, `sdir`, `XXXX`) by saving and restoring original index bytes, and remove the duplicate 4th live-split-index repo already covered at line 633.
- Decompose the 200-311-line multi-section tests in `tests/integration/inspect.rs` and `tests/integration/worktrees.rs` into focused `#[test]` functions along their numbered sections, sharing small module-local setup helpers where appropriate.
- Move `remove_worktree_nested_repo_scan_skips_symlink_dirs_and_fails_closed_on_unreadable_dirs` from `tests/integration/inspect.rs` to `tests/integration/worktrees.rs`, and split `validate_index_format_bytes_and_edit_tree` in `tests/integration/transactions.rs` so `validate_index_format_bytes` lives in `tests/integration/inspect.rs` and `edit_tree` stays in `tests/integration/transactions.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
