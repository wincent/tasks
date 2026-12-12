# TASKS-512: Decompose history_and_transactions.rs and split store_mutations.rs into domain-focused modules

Status: merged

## Description

Split from `TASKS-492` (Findings 3 part 4, 5 parts 1-2, 8 redundant `BareRepoWorktreesLayout` wrappers, and 9 `store_mutations.rs` stale comments).

## Problem

1. `tests/integration/history_and_transactions.rs` (253 lines, 2 tests) is a grab-bag module mixing `tasks::history` (`tree_changes_history_paths_records_and_topic_blobs`) and `tasks::transactions` (`validate_index_format_bytes_and_edit_tree`), even though `tests/integration/transactions.rs` and `src/history.rs` unit tests already exist.
2. `tests/integration/store_mutations.rs` (2,004 lines, 28 tests) bundles three distinct domains: core store mutations, 7 bare-repo/worktrees-layout tests (`L871-1053`, `L1163-1593`, ~615 lines, with trivial `BareRepoWorktreesLayout` wrappers at `L1163-1176`), and 7 `tasks store` artifact tests (`L825-870`, `L1700-2004`, ~350 lines).
3. `tests/integration/store_mutations.rs:1054` (`prospective_mutating_commands_bootstrap_tasks_checkout_so_piped_paths_exist`, 2.65s) runs 7 separate `TempDir` blocks sequentially in one mega-test, and lines `249,381,506,681,738,1054` retain leftover non-sequential comment numbering and obsolete Go-port references.

## Fix Approach

- Move `validate_index_format_bytes_and_edit_tree` to `tests/integration/transactions.rs` (or `src/transactions.rs`), move the `history` coverage into focused `src/history.rs` unit tests, and delete `tests/integration/history_and_transactions.rs` (updating `tests/integration.rs`).
- Extract `tests/integration/bare_worktrees_layout.rs` (removing the redundant `BareRepoWorktreesLayout` wrappers from `store_mutations.rs:1163-1176`) and `tests/integration/store_artifacts.rs`, registering both in `tests/integration.rs` while keeping `#![deny(unsafe_code)]` intact.
- Decompose `prospective_mutating_commands_bootstrap_tasks_checkout_so_piped_paths_exist` into focused single-behavior `#[test]` functions (sharing small private setup helpers) and clean up leftover non-sequential section numbering and obsolete Go-port comments in `store_mutations.rs` and extracted modules.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
