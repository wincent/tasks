# TASKS-469: Use non-strict read_any and read_for_display in inspect_final_parallel_tasks and cmd_tail

Status: merged

## Description

Source: `TASKS-455` (Correctness Finding 6).

## Problem

All launch/merge paths read tickets with `store.read_working(n)` (`strict_parse = false`) and all other display commands (`cmd_show`, `cmd_worktree`, `cmd_sh`) use `store.read_for_display(n)` (`strict_parse = false`). Only two production call sites still call strict `store.read(n)`:

1. `inspect_final_parallel_tasks` (`src/cli/workflow/parallel.rs:309`) silently drops `Err` from `store.read(n)` when a task has a heading/filename mismatch, leaving `final_status` empty and misreporting `"merged"` or `"closed"` parallel tasks as `"done"`.
2. `cmd_tail` (`src/cli/mod.rs:2226`) refuses to follow an active or finished task's Pi session when the ticket has a heading/filename mismatch, invalid status, or conflict markers, even though `tasks run`, `tasks pi`, `tasks show`, `tasks worktree`, and `tasks sh` accept it.

## Fix Approach

- Switch `inspect_final_parallel_tasks` (`src/cli/workflow/parallel.rs:309`) to `store.read_any(n)` and `cmd_tail` (`src/cli/mod.rs:2226`) to `store.read_for_display(n)`.
- Add integration tests in `tests/integration/parallel.rs` and `tests/integration/tail.rs` covering a ticket with a heading/filename mismatch.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
