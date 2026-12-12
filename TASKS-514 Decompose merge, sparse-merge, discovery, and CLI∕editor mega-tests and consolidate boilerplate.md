# TASKS-514: Decompose merge, sparse-merge, discovery, and CLI/editor mega-tests and consolidate boilerplate

Status: merged

## Description

Split from `TASKS-492` (Findings 3 parts 2/3/7/8/9, 4 part 3, 5 part 3 `merge.rs:376` and part 4 `cli.rs:536`, 8 inline repo setup & `invoke_cli` consistency, and 9 `sparse_merge.rs` stale comments).

## Problem

1. Multi-topic mega-tests reduce parallelism and obscure failure localization:
   - `tests/integration/merge_hooks.rs:651` (`concurrent_metadata_update_during_pre_merge_commit_fails_cas_without_overwriting`, 3.68s, 223L, 3 independent `TempDir` blocks)
   - `tests/integration/merge.rs:106` (2.90s, 3 separate `TempDir` blocks) and `:376` (`mid_run_topic_change_aborts_auto_merge_and_no_change_close_uses_run_result_heading`, 2.49s, 2 unrelated `TempDir` + mock-`pi` launcher blocks)
   - `tests/integration/command_editor.rs:267` (195L, 6 unrelated sub-cases, 1.24s)
   - `tests/integration/discovery.rs:308` (8 separate `init_git_repo` blocks) and `:1642` (219L, 11 sub-cases)
   - `tests/integration/sparse_merge.rs:1540` (169L, 1.19s, plus stale comment numbering/Go-port comments)
2. `tests/integration/merge.rs:1017` (`concurrent_merges_with_metadata_commits_create_and_cleanup_do_not_contend_or_deadlock`, 5.54s, slowest integration test) runs up to 40 synchronous `TaskStore` status commits + 3 creates + 10 cleanup passes against 4 concurrent merges.
3. `tests/integration/cli.rs:536` (`body_file_supports_fifo_and_process_substitution_and_rejects_dir_and_oversized`) overlaps directly with `tests/integration/command_editor.rs:28` on FIFO and `bash <(...)` `--body-file` coverage.
4. Inline `git init` + `config user.*` + `add` + `commit` setup is duplicated in `tests/integration/inspect.rs:39-47`, `tests/integration/store_listing_history.rs:1035-1042`, and `tests/integration/command_editor.rs:21` (which also discards `init_tasks_repo`'s canonical `home`), and `invoke` is inconsistently aliased (`invoke_cli` in `merge.rs`/`merge_signing_and_sync.rs` vs `invoke_cli_with` in `cli.rs`/`presentation.rs`).

## Fix Approach

- Decompose the listed mega-tests in `merge_hooks.rs`, `merge.rs`, `command_editor.rs`, `discovery.rs`, and `sparse_merge.rs` into focused single-behavior `#[test]` functions (sharing small private setup helpers), moving the `tasks run` launcher cases from `merge.rs:376` to `tests/integration/pi_launcher_workflows.rs` and cleaning stale numbering/Go-port comments.
- Cap metadata churn in `tests/integration/merge.rs:1017` (e.g., `ops >= 12`, `runs >= 3`) to trim fsync contention while preserving concurrent merge/create/cleanup deadlock coverage.
- Consolidate `--body-file` tests from `tests/integration/cli.rs:536` into `tests/integration/command_editor.rs` without losing any edge-case assertions (FIFO, process substitution, directory, oversized input).
- Replace inline repo setup in `inspect.rs:39-47`, `store_listing_history.rs:1035-1042`, and `command_editor.rs:21` with `init_basic_repo`/`init_tasks_repo`, and standardize `invoke_cli`/`invoke_cli_with` imports across `merge.rs`, `merge_signing_and_sync.rs`, `cli.rs`, and `presentation.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
