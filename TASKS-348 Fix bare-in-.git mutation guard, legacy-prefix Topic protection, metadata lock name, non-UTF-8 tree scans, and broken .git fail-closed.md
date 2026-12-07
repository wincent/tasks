# TASKS-348: Fix bare-in-.git mutation guard, legacy-prefix Topic protection, metadata lock name, non-UTF-8 tree scans, and broken .git fail-closed

Status: active
Topic: rust

## Description

Follow-up parity fixes identified in the post-wave re-audit (`850cf4c` / verified still present on `fe583e2`). Each item closes a specific residual gap from an earlier merged task (`TASKS-321`, `TASKS-326`, `TASKS-327`, `TASKS-329`, `TASKS-331`) with no overlap against `TASKS-343` through `TASKS-347`.

## Scope & Required Changes

- **Reject bare-in-`.git` container root on all store-mutating commands (follow-up to `TASKS-327`, `src/cli/mod.rs:449`)**: `discovery.rs:1221` sets `work_dir: Some(<repo>)` for a bare-in-`.git` container root even when `repo.is_bare()` is true, so `require_implementation_worktree` (`if opened.work_dir.is_none()`) currently allows `init`, `create`, `edit`, `close`, `comment`, `archive`, `unarchive`, and mutating `store` from `<repo>` instead of failing with exit 1 (`run task commands from an implementation worktree`). Update `require_implementation_worktree` to check `opened.repo.is_bare() || opened.work_dir.is_none()` (matching `worktrees.rs:113` and `cli/workflow.rs`).
- **Protect legacy-prefix `Topic:` tickets during `cleanup` (follow-up to `TASKS-331`, `src/store/mod.rs:136`)**: `parse_ticket_topic_path` filters out tickets where `prefix != expected_prefix` (contradicting Go `internal/store/topics.go:13-20` and the doc comment on `committed_topics_at`), allowing `tasks cleanup --apply` to delete branches still referenced by `Topic:` in legacy-prefix tickets after a repo prefix change. Remove the `expected_prefix` check in `parse_ticket_topic_path` so all valid ticket prefixes protect their `Topic:` destinations in both `committed_topics_at` and `working_topics`.
- **Align metadata lock filename with Go (follow-up to `TASKS-321`, `src/store/mod.rs:339`)**: Replace `.git/tasks/metadata.lock` across all 11 call sites in `src/store/mod.rs` with a shared `metadata_lock_path(&opened.common_dir)` helper returning `repo_state_dir(common_dir).join("lock")` (matching Go `internal/store/session.go:356`) so concurrent Go and Rust processes serialize metadata commits properly.
- **Per-entry non-UTF-8 committed tree filename errors and `read_latest` (follow-up to `TASKS-326`, `src/inspect.rs:338`, `src/store/mod.rs:477, 1161`, `src/history.rs:483`)**: Allow committed `TreeEntry`/`TaskEntry` reads used by `TaskStore::entries` and `tree_ticket_entries` to preserve lossy names alongside `invalid_utf8: true` (matching `read_filesystem_entries`) so non-UTF-8 committed filenames emit per-entry scan errors instead of aborting partial `list`/`check` results or unrelated `show` lookups. Remove the `if entry.invalid_utf8 { continue; }` skip in `TaskStore::read_latest` (`src/store/mod.rs:1161`) so a highest-numbered non-UTF-8 ticket is not silently skipped.
- **Fail closed on linked worktrees with a deleted `.git` file without `claim-<N>.json` (follow-up to `TASKS-329`, `src/worktrees.rs:263`)**: Remove the `if !dot_git.is_file()` -> `invalid_reason` shortcut in `inspect_worktree_registration` so missing `<checkout>/.git` flows into `open_fail_closed` and fails closed with exit 1 matching Go (`git_worktree_validate`), updating `tests/checkout_worktree_sh_parity.rs` to test invalid saved checkouts via deleted checkout directory or missing `<wt_admin>/commondir` and adding a regression test for deleted `.git` without `claim-<N>.json`.
- **Minor store/tail hygiene (`src/store/mod.rs:3555`, `src/cli/mod.rs:2128`)**: Reuse the bounded `O_NOFOLLOW` witness bytes already loaded at `src/store/mod.rs:3529` in `verify_history_independence` instead of re-reading via raw `fs::read_to_string(&witness_path)`. Hoist `ActivityState::read(&state_dir)` out of the per-task loop in `cmd_tail` active-task inference (`src/cli/mod.rs:2128`).

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Add integration tests covering bare-in-`.git` root rejection for mutating commands, legacy-prefix `Topic:` protection in `cleanup` preview and `--apply`, `.git/tasks/lock` filename creation, partial `list`/`check`/`show` with committed non-UTF-8 filenames and highest-numbered non-UTF-8 `read_latest`, and fail-closed exit 1 on a linked worktree with deleted `.git` and no `claim-<N>.json`.
