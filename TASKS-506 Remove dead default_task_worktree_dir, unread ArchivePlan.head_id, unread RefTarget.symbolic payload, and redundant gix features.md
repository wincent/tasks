# TASKS-506: Remove dead default_task_worktree_dir, unread ArchivePlan.head_id, unread RefTarget.symbolic payload, and redundant gix features

Status: active

## Description

Split from `TASKS-493` (Findings 1, 2, 3, and 4).

## Problem

Four verified dead-code and redundant-feature items exist across library boundaries and `Cargo.toml` (not flagged by `rustc`/`clippy` due to `pub` visibility or transitive feature implication):
1. Dead `pub fn default_task_worktree_dir` (`src/cli/workflow/worktrees.rs:91-93`, re-exported at `src/cli/workflow/mod.rs:46`): zero production callers; kept alive only by a self-referential assertion in `tests/integration/worktrees.rs:13,213-216`.
2. Unread `pub` field `ArchivePlan.head_id` (`src/store/archive.rs:26,99`): populated in `plan_archive` and never read anywhere (`archive_planned_tasks` re-reads `cur_head` under the metadata lock).
3. Redundant `gix` Cargo features `"excludes"` and `"attributes"` in `Cargo.toml:17-18`: already implied by `"basic"`, `"merge"`, and `"status"` in `gix` 0.91.0 (zero transitive crate change in `Cargo.lock`).
4. Unread `String` payload in `RefTarget.symbolic: Option<String>` (`src/inspect.rs:110,146,150,176,245,249` and `src/cli/workflow/cleanup.rs:501,863`): every reader only checks `.symbolic.is_some()` and never reads the allocated target name.

## Fix Approach

- Delete `default_task_worktree_dir` from `src/cli/workflow/worktrees.rs:91-93`, its re-export in `src/cli/workflow/mod.rs:46`, and its import/assertion in `tests/integration/worktrees.rs:13,213-216`.
- Remove `pub head_id: gix::ObjectId` from `ArchivePlan` (`src/store/archive.rs:26`) and its initializer (`src/store/archive.rs:99`).
- Replace `pub symbolic: Option<String>` with `pub symbolic: bool` in `src/inspect.rs:110,146,150,176,245,249` and update the two `.symbolic.is_some()` checks in `src/cli/workflow/cleanup.rs:501,863` (and any matching test struct literals).
- Remove `"excludes"` and `"attributes"` from `dependencies.gix.features` in `Cargo.toml:17-18` and sync the feature list in `docs/adrs/0013-rust-and-gitoxide-port.md:19`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
