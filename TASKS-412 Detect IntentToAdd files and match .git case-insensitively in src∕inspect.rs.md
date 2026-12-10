# TASKS-412: Detect IntentToAdd files and match .git case-insensitively in src/inspect.rs

Status: merged

## Description

Origin: `TASKS-406` (Finding 1) and `TASKS-405` (Finding 4), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

1. In `status_and_index_audit` (`src/inspect.rs:1084`), `EntryStatus::NeedsUpdate(_) | EntryStatus::IntentToAdd` is mapped to `0` and dropped from `by_path`, and `IndexAudit` (`src/inspect.rs:841-858`) omits `IndexFlags::INTENT_TO_ADD`. Consequently, `git add -N` files (` A path`) are invisible to `require_clean_worktree`, `destination_changes`, `remove_worktree_with_cwd`, `tasks merge`, and `tasks cleanup --apply`, causing `tasks merge` and `tasks cleanup --apply` to treat worktrees with uncommitted `git add -N` files as clean and permanently destroy those files.
2. `validate_literal_path` (`src/inspect.rs:253`), `visit_readable_dir` (`src/inspect.rs:664`), and `check_no_nested_git_repos` (`src/inspect.rs:1254`) compare against exact lowercase `".git"` instead of ASCII case-insensitive matching used in `src/safe_fs.rs` and `src/store/task.rs:226`. On case-insensitive filesystems (macOS APFS), a nested `.GIT` / `.Git` repository evades `check_no_nested_git_repos` before `fs::remove_dir_all`, and `.GIT` components pass `validate_literal_path`.

## Fix Approach

- In `src/inspect.rs:1084`, map `EntryStatus::IntentToAdd` to `STATUS_WT_NEW` (matching Git's ` A` unstaged-addition semantics) instead of `0`, and track `has_intent_to_add` in `IndexAudit` if helpful for index-flag diagnostics.
- Compare against `b".git"` using `eq_ignore_ascii_case` in `validate_literal_path` (`src/inspect.rs:253`), `visit_readable_dir` (`src/inspect.rs:664`), and `check_no_nested_git_repos` (`src/inspect.rs:1254`), matching `src/safe_fs.rs`.
- Add regression tests in `tests/integration/inspect.rs`, `tests/integration/merge.rs`, and `tests/integration/cleanup.rs` verifying `git add -N` files block merge/cleanup/removal and `.GIT` paths/nested repos are rejected/protected.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
