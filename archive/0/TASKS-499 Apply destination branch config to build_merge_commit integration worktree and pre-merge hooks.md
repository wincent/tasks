# TASKS-499: Apply destination branch config to build_merge_commit integration worktree and pre-merge hooks

Status: merged

## Description

Split from `TASKS-491` (Finding 1).

## Problem

In `src/cli/workflow/merge.rs:479-510` (`build_merge_commit`), the detached temporary integration worktree is opened via `int_open = open_fail_closed(&int_dir, env, ...)` and passed directly to `merge_clean_into_index` (line 483) and `run_hook_if_present_streaming` for `pre-merge-commit`, `prepare-commit-msg`, and `commit-msg` (lines 492-510). Because `int_open` has a detached `HEAD` and a temporary worktree `git_dir`, any `[includeIf "onbranch:<dest>"]` or destination `config.worktree` settings for `core.hooksPath`, `core.attributesFile`, `merge.<name>.driver`, `merge.default`, `filter.*`, `core.autocrlf`, `core.eol`, or `core.safecrlf` are silently ignored during 3-way merge creation and pre-merge hooks—even though `publish_merge` already resolved `dest_records`, `post-merge` (line 1003) runs on `dest_open` and honors them, and `cleanup`'s `merge_would_keep_tree` (`src/transactions.rs:1335-1346`) replaces the config snapshot with branch-context records. This violates `docs/adrs/0009-task-destinations-and-merge-concurrency.md`.

## Fix Approach

- Immediately after opening `int_open` in `build_merge_commit` (`src/cli/workflow/merge.rs`), replace `int_open.effective_records` with `dest_records.to_vec()` and update `int_open.repo`'s config snapshot via `build_gix_config_from_records(dest_records, env, ...)` (matching the pattern used in `merge_would_keep_tree`), while keeping `int_open.work_dir` as the working directory for relative `core.hooksPath` resolution and hook execution.
- Ensure external merge-driver and filter-driver refusal guards remain active on the updated `int_open` config snapshot.
- Add integration tests in `tests/integration/merge_hooks.rs` verifying that `[includeIf "onbranch:<dest>"]` and destination `config.worktree` settings (such as `core.hooksPath` for `pre-merge-commit`/`commit-msg` and merge/filter settings) take effect during `build_merge_commit`.

## Verification

- `bin/test` (including `cargo test --test integration merge_hooks` and full suite)
- `bin/vet`
- `bin/check-format`
