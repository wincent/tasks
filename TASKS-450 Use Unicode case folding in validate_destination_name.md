# TASKS-450: Use Unicode case folding in validate_destination_name

Status: active

## Description

Optional follow-up from the v0.12.0 release readiness sweep at `HEAD` `7fadab17d83e5b695222b93bc1fa0b861477c2ef` (refining `task_branch_prefix` / commit `da09fc4`).

## Problem

`validate_destination_name` (`src/store/topics.rs:44-45`) uses `to_ascii_lowercase()` when comparing `topic` and `task_branch_prefix`, whereas `auto_remove_merged_checkout` (`src/cli/workflow/merge.rs:1056-1059`) and `cleanup.rs` (`src/cli/workflow/cleanup.rs:243,255,273,279`) use Unicode `to_lowercase()` for case-insensitive topic comparisons. Because `normalize_task_branch_prefix` permits non-ASCII UTF-8 prefixes (tested with `"ééé"` in `src/store/task.rs`), a mixed-case non-ASCII prefix such as `"ÉÉÉ/"` will not detect case-insensitive conflicts against `Topic: ééé` or `Topic: ééé/demo-1` on case-insensitive filesystems.

## Fix Approach

- Use `to_lowercase()` for `topic` and `task_branch_prefix` in `validate_destination_name` (`src/store/topics.rs:44-45`) so destination reservation matches the Unicode case-folding used in `merge.rs` and `cleanup.rs`.
- Add unit tests in `src/store/topics.rs` covering non-ASCII mixed-case `task_branch_prefix` and `topic` conflicts.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
