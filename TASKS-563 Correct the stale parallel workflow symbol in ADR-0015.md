# TASKS-563: Correct the stale parallel workflow symbol in ADR-0015

Status: active

## Description

## Problem

At `4c25a66`, the context and current-candidates sections of `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md` direct readers to `launch_parallel_runs_inner`, which TASKS-537 removed. The implementation is now directly in `src/cli/workflow/parallel.rs::launch_parallel_runs_with_stdout_status`.

## Acceptance

Update or remove the stale live candidate reference in both places. Preserve point-in-time metrics as historical snapshots; do not perform a line-count refresh or unrelated rewrite.

## Verification

Confirm the referenced symbol with `rg` and run `bin/check-format`.
