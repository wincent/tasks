# TASKS-509: Remove redundant index_from_tree walk in sync_checked_out_worktree_spec

Status: merged

## Description

Split from `TASKS-489` (Finding 3).

## Problem

`TaskStore::sync_checked_out_worktree_spec` (`src/store/commit.rs:517-602`) calls `wt_opened.repo.index_from_tree(&new_tree)` at lines 572-575, recursively walking the entire `refs/heads/tasks` tree (all active tickets, all `archive/<bucket>/` trees, and all `storage/<ID>/` artifact subtrees) to build a full `gix::index::State` in memory on every checked-out metadata commit (`create`, `comment`, `close`, `edit`, `archive`, `unarchive`, `store`, and status updates during `run`/`merge`). Its sole use (lines 586-596) is looking up `entry.id` and `entry.mode` for each item in `upserts`, even though `commit_spec_locked` (`src/store/commit.rs:453-467`) already resolved the exact `(blob_id, u.mode)` for every upsert immediately beforehand.

## Fix Approach

- Pass the already-resolved `(blob_id, u.mode)` for each upsert into `sync_checked_out_worktree_spec` (for example, storing `blob_id` alongside each `UpsertItem` or passing `&[(UpsertItem, gix::ObjectId)]`).
- Map `u.mode` (`0o100644` -> `gix::index::entry::Mode::FILE`, `0o100755` -> `gix::index::entry::Mode::FILE_EXECUTABLE`) directly when updating the worktree index.
- Delete the unused `new_tree` parameter and the `wt_opened.repo.index_from_tree(&new_tree)` call and error path.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
