# TASKS-500: Run create_tasks_commit commit signers in common_dir or tasks worktree context

Status: active

## Description

Split from `TASKS-491` (Finding 2).

## Problem

In `src/store/commit.rs:993` (`create_tasks_commit`), signing policy is evaluated from shared branch-context config (`evaluate_branch_config(opened, env, BRANCH)?`), but `sign_payload` is executed with `dir = opened.work_dir.as_deref().unwrap_or(&opened.common_dir)` (the caller's checkout, such as `main` or a task worktree). When `tasks` is not checked out (prospective mode) or the command runs from an unrelated worktree, relative `gpg.program`, `gpg.ssh.program`, `user.signingKey`, and `gpg.ssh.defaultKeyCommand` paths resolve against the caller's worktree rather than `opened.common_dir` (or the verified `tasks/` worktree)—contradicting `docs/adrs/0009-task-destinations-and-merge-concurrency.md` and `publish_merge` (`src/cli/workflow/merge.rs:607`, tested by `tests/integration/merge_signing_and_sync.rs:588-595`).

## Fix Approach

- Pass the signing working directory explicitly into `create_tasks_commit` (`src/store/commit.rs`), using the verified `tasks/` worktree path when checked out and `&opened.common_dir` when prospective (or consistently `&opened.common_dir` to match `evaluate_branch_config`'s `common_dir` context—verify consistency with `publish_merge` and existing signing tests).
- Update callers of `create_tasks_commit` in `src/store/commit.rs` and `src/store/bootstrap.rs` (if any) to supply the resolved signing directory.
- Add an integration test in `tests/integration/merge_signing_and_sync.rs` verifying that relative `gpg.program` / `user.signingKey` paths resolve consistently when creating/updating tasks from an unrelated worktree or prospective checkout.

## Verification

- `bin/test` (including `cargo test --test integration merge_signing_and_sync` and `signing`)
- `bin/vet`
- `bin/check-format`
