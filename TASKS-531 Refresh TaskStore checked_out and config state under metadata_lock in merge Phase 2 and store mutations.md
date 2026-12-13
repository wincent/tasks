# TASKS-531: Refresh TaskStore checked_out and config state under metadata_lock in merge Phase 2 and store mutations

Status: active

## Description

## Problem

`TaskStore` caches `checked_out` and `config` when opened, and several locked mutation paths fail to refresh them after acquiring `metadata_lock`:

- **Merge Phase 2 stale `checked_out == false` (`src/cli/workflow/merge.rs:953-956`, `src/store/crud.rs:246-304`)**: If `store` was opened prospectively (`checked_out == false`) and a Phase 1 hook (`pre-merge-commit`, `prepare-commit-msg`, `commit-msg`) or concurrent process checks out `tasks/` and leaves uncommitted edits on `task_rel_path` without advancing `refs/heads/tasks`, `publish_merge` calls `store.require_clean(&[task_rel_path])`, which enters `if !self.checked_out`, skips inspecting `self.worktree_path`, and returns `Ok(())`. `dest_ref` is then published before `commit_status_for_topic` fails on the dirty checkout (ADR-0009 violation).
- **`commit_spec_locked` / `commit_changes` stale `checked_out == false` (`src/store/commit.rs:172-205`, `src/store/crud.rs:350-382`)**: When `!self.checked_out && !spec.bootstrap_checkout`, `commit_spec_locked` never checks whether `self.worktree_path` materialized on disk before `metadata_lock`, committing to `refs/heads/tasks` without validating or mirroring to `tasks/` (ADR-0010 violation).
- **Stale `self.config` and `self.checked_out` on head advance (`src/store/crud.rs:195-218`, `src/store/archive.rs:114-154, 196-219`)**: `create_task`, `archive_planned_tasks`, and `move_tasks` overwrite `self.head_id = cur_head` under `metadata_lock` without reloading `.tasks.yml` into `self.config` (and `archive_planned_tasks`/`move_tasks` do not refresh `self.checked_out`), unlike `confirm_merge_destination` and `commit_status_for_topic`.

## Fix Approach

- In `TaskStore::require_clean` (`src/store/crud.rs`), when `!self.checked_out`, inspect `fs::symlink_metadata(&self.worktree_path)` (propagating non-`NotFound` errors); if `self.worktree_path` exists, validate cleanliness via the checked-out path (and in `publish_merge` at `src/cli/workflow/merge.rs:953-956`, ensure validation under `metadata_lock` sees any newly materialized `tasks/` checkout and matches `pinned_metadata_head`).
- In `TaskStore::commit_spec_locked` (`src/store/commit.rs`), when `!self.checked_out`, check `fs::symlink_metadata(&self.worktree_path)` under `metadata_lock`; if present, validate with `Self::ensure_checkout_locked(self.opened, self.env)?` and set `self.checked_out = true` before step 5 (consolidating the ad-hoc check currently in `create_task`).
- In `TaskStore::create_task` (`src/store/crud.rs`), `TaskStore::move_tasks`, and `TaskStore::archive_planned_tasks` (`src/store/archive.rs`), refresh via `TaskStore::open(self.opened, self.env)?` under `metadata_lock` (and in `archive_planned_tasks`, return a retry error if `fresh.config.prefix != self.config.prefix` since the plan was built).
- Add regression tests covering (1) a prospective merge where a Phase 1 hook checks out `tasks/` and dirties the ticket, (2) `commit_changes` when `tasks/` appears concurrently after opening prospectively, and (3) concurrent `.tasks.yml` update before `create_task`/`move_tasks`/`archive_planned_tasks` acquires `metadata_lock`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
