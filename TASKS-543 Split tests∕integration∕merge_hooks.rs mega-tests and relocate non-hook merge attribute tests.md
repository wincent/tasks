# TASKS-543: Split tests/integration/merge_hooks.rs mega-tests and relocate non-hook merge attribute tests

Status: active

## Description

## Problem

Three oversized multi-fixture mega-tests in `tests/integration/merge_hooks.rs` serialize 9 independent `TempDir` repository setups into 3 `#[test]` functions, making `merge_hooks` the 2nd slowest integration module (5.48s) and hiding later subcase failures:

- `tests/integration/merge_hooks.rs:1344-1704` (`build_merge_commit_honors_onbranch_and_worktree_merge_attributes_crlf_and_guards`): 361 lines, 5 independent `TempDir::new()` / `init_tasks_repo` setups (48 `run_git` + 10 `invoke_cli` calls), 2.70s sequential / 4.45s under 4-worker load — the single slowest test in the suite. Three of its four cases (`merge=union`, external merge driver guard, external filter guard) test merge attributes/filters/CRLF rather than merge hooks.
- `tests/integration/merge_hooks.rs:1161-1342` (`build_merge_commit_honors_dest_worktree_config_hooks_and_sparse_checkout`): 182 lines, 2 independent `TempDir` setups (1.73s seq / 2.68s parallel).
- `tests/integration/merge_hooks.rs:971-1159` (`build_merge_commit_honors_onbranch_hooks_path_and_relative_hooks_dir`): 189 lines, 2 independent `TempDir` setups (1.57s seq / 2.37s parallel).

## Fix Approach

- Split each independent `{ let tmp = TempDir::new()... }` block in these three tests into its own focused `#[test]` function so `cargo test` can schedule them in parallel and localize failures cleanly.
- Relocate the non-hook merge attribute (`merge=union`), external merge driver refusal, external filter refusal, and CRLF config cases into `tests/integration/merge.rs` (keeping `tests/integration.rs` untouched and preserving all assertions and coverage).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
