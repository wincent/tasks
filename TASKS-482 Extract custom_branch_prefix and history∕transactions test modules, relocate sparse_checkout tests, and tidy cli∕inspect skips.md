# TASKS-482: Extract custom_branch_prefix and history/transactions test modules, relocate sparse_checkout tests, and tidy cli/inspect skips

Status: active

## Description

Source: `TASKS-456` (Test Suite Findings 6 and 8 for `worktrees.rs`, `inspect.rs`, and `cli.rs`).

## Problem

1. `tests/integration/worktrees.rs` (2,966 lines) contains `tasks::sparse_merge` tests (`lines 177-323`) overlapping `tests/integration/sparse_merge.rs`, 440 lines of cross-cutting `custom_task_branch_prefix_*` tests (`lines 1316-1754`), and an ad-hoc case-sensitivity probe (`line 2334`).
2. `tests/integration/inspect.rs` contains `tasks::history` tests (`lines 513-647`) and `tasks::transactions` tests (`lines 649-753`), plus 5 silent `if is_root() { return; }` skips (`lines 31, 162, 271, 407, 1082`).
3. `tests/integration/cli.rs:1283` (`help_usage_exit_codes_and_mutating_typo_refusal`) initializes a full Git repo (`init_tasks_repo_with` + `tasks init`) even though lines 1296-1392 test pure repo-free help/usage formatting.

## Fix Approach

- Extract `tests/integration/worktrees.rs:1316-1754` into a dedicated `tests/integration/custom_branch_prefix.rs` module registered in `tests/integration.rs`, relocate `worktrees.rs:177-323` into `tests/integration/sparse_merge.rs` (avoiding duplicate coverage if already covered), and replace `worktrees.rs:2334`'s ad-hoc case-sensitivity check with `fixtures::is_case_insensitive_fs`.
- Move `tests/integration/inspect.rs:513-753` (`history` and `transactions` tests) into a cohesive `tests/integration/history_and_transactions.rs` module registered in `tests/integration.rs`, and emit explicit `eprintln!` skip diagnostics when root-incompatible permission tests in `inspect.rs` cannot run as root.
- Run the repo-free help/usage assertions in `tests/integration/cli.rs:1283` without `init_tasks_repo_with` (e.g., against an empty `TempDir` or split into a repo-free test).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
