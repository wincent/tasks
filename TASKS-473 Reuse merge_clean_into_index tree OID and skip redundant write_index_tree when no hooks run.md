# TASKS-473: Reuse merge_clean_into_index tree OID and skip redundant write_index_tree when no hooks run

Status: active

## Description

Source: `TASKS-453` (Performance Finding 4 — pure simplification).

## Problem

`merge_clean_into_index` (`src/sparse_merge.rs:193-432`) already computes, persists, and returns `Ok(merged_tree_id)`, but `build_merge_commit` (`src/cli/workflow/merge.rs:483-518`) discards that OID and immediately calls `write_index_tree(int_open)?` (line 491), rebuilding every tree object in the repository from `.git/index`. It then unconditionally calls `write_index_tree(int_open)?` a second time at line 518 even when none of `pre-merge-commit`, `prepare-commit-msg`, or `commit-msg` hooks exist.

## Fix Approach

- Capture `let initial_tree = merge_clean_into_index(int_open, source_tip)...?;` in `build_merge_commit` (`src/cli/workflow/merge.rs:483-491`) and set `merged_tree = Some(initial_tree)`, removing the first `write_index_tree(int_open)?` call.
- Have `run_hook_if_present_streaming` (`src/cli/workflow/hooks.rs:103`) return `Result<bool, String>` indicating whether a hook actually ran.
- At `src/cli/workflow/merge.rs:518`, only call `write_index_tree(int_open)?` if at least one hook executed; otherwise reuse `initial_tree`. (Preserve existing hook-edited index tree tests.)

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
