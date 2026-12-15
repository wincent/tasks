# TASKS-547: Refresh post-sweep module line-count thresholds in ADR-0015

Status: merged

## Description

## Problem

In `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md` (lines 40 and 48), the baseline figures still list `src/inspect.rs` at `~1,486 production lines` (`status_and_index_audit` at `~332` lines) and state that only `src/discovery.rs` sits above the ~2,000-line single-read threshold. Following commits merged after `8fc1642` (plus this technical debt sweep's edits to `src/discovery.rs`, `src/inspect.rs`, `src/safe_fs.rs`, `src/sparse_merge.rs`, `src/worktrees.rs`, and `src/store/`), `src/inspect.rs` has crossed the ~2,000-line single-read threshold alongside `src/discovery.rs`, making that threshold claim out of date.

## Fix Approach

- Re-measure current production and total line counts (e.g. via `bin/cloc` and `wc -l` / inspection of `status_and_index_audit`) after the preceding sweep tasks have merged.
- Update lines 40 and 48 of `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md` so all modules above the ~2,000-line single-read threshold (`src/discovery.rs` and `src/inspect.rs`, plus any others if applicable) and the adjacent figures (`status_and_index_audit`, `src/safe_fs.rs`, `src/sparse_merge.rs`) accurately reflect the post-sweep codebase.
- Keep all Markdown paragraphs and list items unwrapped (single lines) and preserve ADR-0015's concise style.

## Verification

- `bin/check-format`
