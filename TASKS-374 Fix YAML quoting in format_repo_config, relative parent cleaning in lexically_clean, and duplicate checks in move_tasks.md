# TASKS-374: Fix YAML quoting in format_repo_config, relative parent cleaning in lexically_clean, and duplicate checks in move_tasks

Status: merged

## Description

Split from `TASKS-360` (#9) (Correctness audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/store/task.rs:357-366` (`format_repo_config`, `parse_repo_config`)
- `src/discovery.rs:685-701` (`lexically_clean`)
- `src/config.rs:14-45` (`clean_path` reference behavior)
- `src/store/mod.rs:2684-2720` (`TaskStore::move_tasks`)

## Problem

Three small library/API edge cases can break callers or round-tripping:

1. `format_repo_config` emits `default_target_branch: {}` unquoted, so valid Git branch names starting with YAML syntax indicators (such as `@release`, `!main`, `%dev`, `{dev}`, or `'name'`) fail round-trip parsing in `parse_repo_config`.
2. `discovery::lexically_clean` calls `out.pop()` on every `Component::ParentDir` even when `out` has no normal components, silently dropping leading `..` on relative paths (`../foo` becomes `foo`, `a/../../b` becomes `b`), unlike `src/config.rs:14-45`.
3. `TaskStore::move_tasks` does not reject duplicate task numbers for direct library callers (CLI rejects them in `resolve_task_numbers`); calling `move_tasks(&[1, 1], ...)` commits `refs/heads/tasks` and then fails with `EEXIST` in `sync_checked_out_worktree_spec`, desynchronizing checked-out `tasks/`.

## Fix Approach

- Quote `default_target_branch` in `format_repo_config` when it requires YAML quoting (using a small local scalar-quoting helper, no new dependencies) and verify round-trip compatibility with `parse_repo_config`.
- Update `discovery::lexically_clean` to preserve leading `..` components on relative paths (matching `src/config.rs:14-45`).
- Reject duplicate ticket numbers up front in `TaskStore::move_tasks` before staging or committing.
- Add targeted unit tests for each of the three edge cases.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
