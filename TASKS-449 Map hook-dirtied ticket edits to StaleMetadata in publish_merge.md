# TASKS-449: Map hook-dirtied ticket edits to StaleMetadata in publish_merge

Status: merged

## Description

Optional follow-up from the v0.12.0 release readiness sweep at `HEAD` `7fadab17d83e5b695222b93bc1fa0b861477c2ef` (refining `TASKS-414` / commit `17de907`).

## Problem

In `publish_merge` (`src/cli/workflow/merge.rs:895`), `store.require_clean(&[task_rel_path])?` converts dirty-ticket errors via `From<String> for PublishMergeError` into `PublishMergeError::Other`. When an external pre-commit merge hook leaves uncommitted edits on the task's ticket in `tasks/`, `merge_task_locked` treats that as `PublishMergeError::Other` and attempts `store.commit_status_for_topic(number, "blocked", ...)`, which also fails because the ticket is dirty and appends a noisy secondary error (`could not record blocked status: ...`). Committed concurrent edits to the ticket already return `PublishMergeError::StaleMetadata` and skip the `blocked` overwrite cleanly.

## Fix Approach

- Map `store.require_clean(&[task_rel_path])` failures in `publish_merge` (`src/cli/workflow/merge.rs:895`) to `PublishMergeError::StaleMetadata` so `merge_task_locked` reports the dirty ticket cleanly without attempting to mark the task `blocked`.
- Add a regression test in `tests/integration/merge.rs` where `pre-merge-commit` leaves an uncommitted edit on the task's ticket in `tasks/`, verifying the merge aborts without overwriting the draft or emitting a secondary `blocked`-recording error.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
