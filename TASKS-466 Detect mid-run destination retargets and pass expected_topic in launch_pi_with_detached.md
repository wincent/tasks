# TASKS-466: Detect mid-run destination retargets and pass expected_topic in launch_pi_with_detached

Status: active

## Description

Source: `TASKS-455` (Correctness Finding 3).

## Problem

`launch_pi_with_detached` (`src/cli/workflow/launch.rs:388, 919-1003`) resolves `topic` and `default_target` once before launching Pi. While the auto-merge path (`merge_task_locked(..., Some(&topic), ...)` at line 1024) re-opens `TaskStore` and rejects mid-run destination retargets, the no-new-commits path (lines 919-999) and the `interactive || no_merge` path (lines 1001-1018) check ancestry against the stale pre-run `topic`/`default_target` and pass `expected_topic: None` to `store.commit_status_for_topic` (lines 952, 983, 1002). If a task is retargeted on `refs/heads/tasks` while Pi runs and Pi exits with no new commits (or under `--no-merge` / interactive `pi`), `launch_pi_with_detached` can silently close or block the task against the stale destination (violating ADR-0009).

## Fix Approach

- Before line 919 in `launch_pi_with_detached` (`src/cli/workflow/launch.rs`), refresh `TaskStore::open(opened, env)` and verify that `resolve_task_destination` still matches `topic`, returning an explicit mid-run retarget error matching `merge_task_locked` if it changed.
- Pass `Some(&topic)` as `expected_topic` to `store.commit_status_for_topic` at lines 952, 983, and 1002.
- Add an integration test in `tests/integration/pi_launcher_workflows.rs` covering a mid-run `Topic:` retarget when Pi exits without creating new commits (and/or under `--no-merge`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
