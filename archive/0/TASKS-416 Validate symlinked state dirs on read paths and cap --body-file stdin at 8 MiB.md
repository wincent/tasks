# TASKS-416: Validate symlinked state dirs on read paths and cap --body-file stdin at 8 MiB

Status: merged

## Description

Origin: `TASKS-405` (Findings 5 and 7), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

1. Read-only state inspection follows a symlinked `<common_dir>/tasks` state directory instead of failing closed per `docs/adrs/0008-security-trust-boundaries.md`: `ActivityState::read` (`src/cli/workflow/status.rs:121-150`) calls `fs::read_dir(directory)` directly without `state::validate_existing_state_dir`, and `read_task_session` (`src/cli/workflow/sessions.rs:193`, also called from `src/cli/mod.rs:2010,2231`) only enforces `O_NOFOLLOW` on the leaf `claim-<N>.json` file. Mutating and cleanup paths (`src/state.rs:112-163`, `src/cli/workflow/cleanup.rs:902-904`, `src/store/crud.rs:41`, `src/cli/workflow/sessions.rs:105`) already reject symlinked `<common_dir>/tasks`.
2. `read_body_input` (`src/cli/mod.rs:566-588`) enforces an 8 MiB cap for `--body-file PATH` via `read_bounded_stream` (line 585), but reads `--body-file -` (stdin) with unbounded `read_to_end` (lines 570, 574).

## Fix Approach

- Validate `state::validate_existing_state_dir` in `ActivityState::read` (`src/cli/workflow/status.rs:121-150`, returning `Result<ActivityState, String>` and propagating state errors at callers in `src/cli/workflow/status.rs`, `src/cli/workflow/watch.rs:401`, and `src/cli/mod.rs:808,2190`) and in `read_task_session` (`src/cli/workflow/sessions.rs:193`).
- In `read_body_input` (`src/cli/mod.rs:566-588`), bound `--body-file -` reads with `reader.take((8 << 20) + 1)` and return an oversized error when input exceeds 8 MiB, matching `--body-file PATH`.
- Add regression tests in `tests/integration/status.rs` and `tests/integration/cli.rs` covering symlinked `<common_dir>/tasks` rejection on read commands (`status`, `list`, `tail`, `worktree`) and oversized `--body-file -` rejection.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
