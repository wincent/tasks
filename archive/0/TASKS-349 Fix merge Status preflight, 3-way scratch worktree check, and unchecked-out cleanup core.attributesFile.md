# TASKS-349: Fix merge Status preflight, 3-way scratch worktree check, and unchecked-out cleanup core.attributesFile

Status: merged
Topic: rust

## Description

Follow-up parity fixes for `tasks merge` and `tasks cleanup` identified in the post-wave re-audit (`850cf4c` / verified still present on `fe583e2`). Closes residual gaps from merged `TASKS-330` and `TASKS-331` with zero overlap against `TASKS-343` through `TASKS-347`.

## Scope & Required Changes

- **Preflight `Status:` validation before publishing merge (follow-up to `TASKS-330`, `src/cli/workflow.rs:1940`)**: Validate `crate::store::parse_status(&task.content)?;` immediately after `store.read_working(number)?` in `merge_task_locked` (before acquiring `merge.lock` or publishing to the destination branch) so a task with an invalid `Status:` line fails before mutating `main` (matching Go `internal/cli/merge.go:73`).
- **3-way merge scratch worktree cleanliness and safe removal after hooks (follow-up to `TASKS-330`, `src/cli/workflow.rs:1502`)**: In `build_merge_commit`, after hooks run, update detached `HEAD` and clean up `MERGE_HEAD`/`MERGE_MSG`, call `require_clean_worktree(&int_open)?` before returning `Ok(commit_id)` so hook-created untracked/unstaged files block publication rather than being silently deleted, and remove the scratch worktree via `remove_worktree(..., false)` printing `Kept temporary merge checkout <path>: <reason>` on refusal (matching Go `internal/cli/merge.go:320-326, 385-391`).
- **Evaluate unchecked-out destination `core.attributesFile` and merge options from branch config (follow-up to `TASKS-331`, `src/transactions.rs:1303`)**: In `merge_would_keep_tree` when `checked_out == false`, do not rely on `opened.repo.clone()`'s caller-worktree config snapshot for `attributes_only` / `tree_merge_options`. Load `core.attributesFile` and merge options strictly from the already-evaluated `evaluate_branch_config(opened, env, destination_ref)` `records` so `[includeIf "onbranch:<dest>"]` `core.attributesFile` rules (e.g. `*.txt merge=union`) are honored fail-closed and caller `--worktree core.attributesFile` settings never leak into unchecked-out targets (matching Go `internal/git/merge_integration.go:360-377`).
- **Surface merge failure secondary errors & align shallow+invalid cleanup precedence (`src/cli/workflow.rs:2065, 7186`)**: On merge failure paths, surface errors from `write_task_session` / `commit_status_for_topic(..., "blocked", ...)` rather than discarding them with `let _ =`. In `check_cleanup_integrated`, remove the redundant early `opened.repo.is_shallow()` check at `src/cli/workflow.rs:7186` (relying on `merge_would_keep_tree`'s check) so a shallow repo with an invalid missing worktree reports the invalid-worktree reason like Go.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Add integration tests covering `merge` rejection on invalid `Status:` with `main` untouched, 3-way merge hook creating an untracked file in the scratch checkout (blocked + kept + `main` untouched), unchecked-out cleanup honoring `[includeIf "onbranch:feat"]` `core.attributesFile` (`*.txt merge=union`) while ignoring caller `--worktree core.attributesFile`, and shallow + invalid-worktree cleanup reason ordering.
