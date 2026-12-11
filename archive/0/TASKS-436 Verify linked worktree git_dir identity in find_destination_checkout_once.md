# TASKS-436: Verify linked worktree git_dir identity in find_destination_checkout_once

Status: merged

## Description

## Problem

`find_destination_checkout_once` (`src/cli/workflow/merge.rs:42-90`) checks only `wt_open.common_dir != opened.common_dir` after calling `open_fail_closed(&wt.path, env, &OpenHooks::default())` on each linked worktree (lines 75-79), unlike `list_checkouts_for_cleanup` (`src/cli/workflow/cleanup.rs:388-438`), `list_all_checkouts` (`src/cli/workflow/worktrees.rs:403-415`), and `resolve_selected_checkout` (`src/cli/workflow/worktrees.rs:468-478`), which all verify `wt_open.git_dir == expected_git_dir`.

When a linked worktree nested inside the primary checkout (such as `.agent-worktrees/<name>`) is missing its `.git` file while its directory and `<common_dir>/worktrees/<name>` still exist -- either because the checkout is broken or transiently mid-`remove_dir_all` during concurrent `auto_remove_merged_checkout` -> `remove_worktree_with_cwd` (`src/inspect.rs:1438-1440`) -- `open_fail_closed(&wt.path, ...)` walks upward and opens the primary checkout (`<repo>`). `find_destination_checkout_once` then counts the primary checkout's `HEAD` a second time and returns `"<topic> is checked out in multiple worktrees; resolve this before merging"`.

Because `find_destination_checkout` (`src/cli/workflow/merge.rs:95-115`) skips retries when `err.contains("checked out in multiple worktrees")` (line 107), concurrent parallel merges (observed in `tests/integration/pi_launcher_workflows.rs::tasks_run_parallel_serializes_concurrent_merge_lock_and_metadata_lock`) can spuriously fail with `main is checked out in multiple worktrees` instead of retrying across the mid-removal window, and genuinely broken nested worktrees are misdiagnosed as duplicate destination checkouts.

## Fix Approach

- In `find_destination_checkout_once` (`src/cli/workflow/merge.rs:65-88`), resolve `expected_git_dir` via `resolve_canonical_path(&opened.common_dir.join("worktrees").join(&wt.name))` (matching `src/cli/workflow/cleanup.rs:388` and `src/cli/workflow/worktrees.rs:403-404`) and check `wt_open.common_dir != opened.common_dir || wt_open.git_dir != expected_git_dir`.
- When `wt_open.git_dir != expected_git_dir` (or `resolve_canonical_path` fails), return an invalid-checkout error (`cannot locate {topic} with invalid checkout ...; inspect \`git worktree list\``) rather than letting upward discovery treat the primary checkout as a second match. This both reports the right error for a broken nested checkout and allows `find_destination_checkout`'s retry loop to recover cleanly across concurrent mid-removal windows.
- Add a deterministic regression test in `tests/integration/merge.rs` where a linked worktree under `.agent-worktrees/` has its `.git` file removed while its directory and `<common_dir>/worktrees/<name>` remain, verifying `tasks merge` reports an invalid checkout error rather than `"checked out in multiple worktrees"`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
