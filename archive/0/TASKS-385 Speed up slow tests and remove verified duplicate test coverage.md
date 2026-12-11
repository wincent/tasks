# TASKS-385: Speed up slow tests and remove verified duplicate test coverage

Status: merged

## Description

Split from `TASKS-361` (#4 slow fixtures / in-process `run_cli` / `src/state.rs`, and #6 duplicate tests) (Test suite audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `tests/adversarial_edge_cases.rs:1085` (`test_merge_preflight_default_builtin_shadowing_and_renames`, 4.62s)
- `tests/store_listing_history_parity.rs:811` (`test_batched_updated_history_archive_moves_merges_and_320_task_benchmark`, 2.71s)
- `tests/command_editor_parity.rs` (3.67s, 66+ binary spawns), `tests/output_parity.rs` (1.40s, 46+ binary spawns, lines 268-357), `tests/state_locking_parity.rs:248-440,561-648`, `tests/cli_parity.rs:1137-1178,1334-1468,1549-1912`
- `tests/checkout_worktree_sh_parity.rs:819-952`, `tests/pi_launcher_workflows.rs:1134-1187`, `tests/e2e_full_port.rs:89-218`
- `src/state.rs:798-801` (`atomic_write_handles_concurrent_same_dir_writes`, 1.25s)

## Problem

Several specific tests dominate `cargo test` wall time (49.42s baseline) or duplicate existing coverage via expensive subprocess spawns (133.5 ms per debug binary spawn vs <1 ms for in-process `run_cli`):

1. `test_merge_preflight_default_builtin_shadowing_and_renames` initializes 11 repos with ~150 `git` spawns even though 8 of 10 matrix cells share an identical commit graph and vary only `.gitattributes` / `.git/config`.
2. `test_batched_updated_history_archive_moves_merges_and_320_task_benchmark` spends ~2.3s (85%) in 320 locked `store.commit_changes` calls when the 320-task query itself takes 211.8 ms.
3. Non-PTY, non-signal CLI checks in `command_editor_parity.rs`, `output_parity.rs`, `state_locking_parity.rs:248-440`, and `cli_parity.rs:1334-1468` spawn `CARGO_BIN_EXE_tasks` instead of calling in-process `run_cli`.
4. `atomic_write_handles_concurrent_same_dir_writes` (`src/state.rs:798`) runs `8 x 25 = 200` APFS `sync_all()` + `sync_directory()` cycles.
5. Four duplicate test groups add runtime without distinct signal: `state_locking_parity.rs:561-648` Case 4 (duplicates `checkout_worktree_sh_parity.rs:819-952`), `pi_launcher_workflows.rs:1134-1187` (10 subprocesses duplicating `cli_parity.rs:1137-1178`), `e2e_full_port.rs:89-218` (Phase-1 smoke tests subsumed by dedicated unit/parity suites), and `output_parity.rs:268-357` (14 subprocesses overlapping `cli_parity.rs:1549-1912`).

## Fix Approach

- Reuse a template commit graph (or in-process `gix` tree/commit creation) in `test_merge_preflight_default_builtin_shadowing_and_renames`, and build the 320-commit fixture in `test_batched_updated_history_archive_moves_merges_and_320_task_benchmark` via `gix` object/tree builders plus one `update-ref` per ADR-0011.
- Convert pure non-PTY/non-signal CLI assertions in `command_editor_parity.rs`, `output_parity.rs`, `state_locking_parity.rs:248-440`, and `cli_parity.rs:1334-1468` to in-process `run_cli`, reserving `CARGO_BIN_EXE_tasks` for PTY, signal, `execve`, non-UTF-8 `argv`, and `<(...)` tests.
- Reduce `src/state.rs:800-801` from `8 x 25` to `4 x 10` barrier-synchronized concurrent writes.
- Remove the 4 duplicate test groups while preserving every distinct assertion: fold the 2-line `StateLock::try_shared` check into `checkout_worktree_sh_parity.rs:819`; fold the 4 extra topic strings and `--background` into `cli_parity.rs:1137`; remove both Phase-1 smoke tests from `e2e_full_port.rs`; retain only the distinct wording assertions from `output_parity.rs:268-357` via in-process `run_cli`.

## Verification

- `bin/test` (record before/after wall time)
- `bin/vet`
- `bin/check-format`
