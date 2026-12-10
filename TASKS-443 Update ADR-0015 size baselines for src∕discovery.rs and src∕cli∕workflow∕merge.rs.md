# TASKS-443: Update ADR-0015 size baselines for src/discovery.rs and src/cli/workflow/merge.rs

Status: active

## Description

Follow-up from the final read-only audit sweep at `HEAD` `c8f7e02c589a383dee37abf9d5c5b285626a809d`.

## Problem

`docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md:50` lists `src/discovery.rs` in Deliberate Counterexamples as `~1,519 production lines` under the premise that it fits inside a `~2,000-line` single read window, and lines `10` and `33` cite the `src/cli/workflow/` submodule range as `~108-1,033` lines. Following `TASKS-410`, `TASKS-414`, `TASKS-417`, `TASKS-418`, and `TASKS-436`, `src/discovery.rs` grew to `~2,052` production lines (`~2,152` total; `open_fail_closed` is `~317` lines) and `src/cli/workflow/merge.rs` grew past `~1,373` production lines.

## Fix Approach

- Measure the current production line counts of `src/discovery.rs` (and `open_fail_closed`) and `src/cli/workflow/merge.rs` at `HEAD`, and update the stale baseline numbers in `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md` (lines `10`, `33`, and `50`, noting `src/discovery.rs` as a future decomposition candidate if it grows further). Do not split production modules or rewrite historical narrative unnecessarily; keep Markdown unwrapped with plain ASCII quotes.

## Verification

- `bin/check-format`
