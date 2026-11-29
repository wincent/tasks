# ADR-0006: Periodic technical debt sweeps

## Status

Accepted. This process is expected to evolve as we identify additional sweep dimensions and refine the instructions to improve signal.

## Context

Day-to-day changes touch only a narrow slice of the codebase. Over time, cross-cutting debt accumulates across packages: hot-path inefficiencies, security gaps, subtle correctness bugs, duplicated helpers, and test suites that grow slower or harder to maintain. Reviewing individual changes rarely reveals whole-codebase patterns, while attempting to fix everything in a single pass produces oversized diffs that are risky to review and poorly suited to `tasks run`, which executes an entire task at a time.

## Decision

Periodically, such as after a substantial body of changes, ahead of a release, or on a recurring cadence chosen by a maintainer, run a structured, multi-phase technical debt sweep across the entire codebase, coordinated through `tasks`. Update the sweep dimensions and procedural instructions in this ADR as future audits show what yields useful findings and what creates noise.

### Discovery sweep

Launch read-only subagents in parallel to inspect the entire codebase, assigning one subagent to each audit dimension so every pass stays focused:

1. Performance improvements: algorithmic bottlenecks, unnecessary allocations, redundant I/O or subprocess work, and inefficient hot paths.
2. Security concerns: trust boundaries, path and symlink handling, input validation, credential or privilege exposure, and unsafe interactions with Git, subprocesses, or C bindings. This complements the open-source leak reviews in [ADR-0001](0001-processes-for-ensuring-suitability-for-open-source.md) and [ADR-0003](0003-monitor-public-repository-for-leaks.md).
3. Other bugs: non-performance, non-security defects such as edge cases, error-handling mistakes, race conditions, and behavioral inconsistencies.
4. Test suite quality: ways to improve the test suite without increasing its cost, including removing duplicate or low-value coverage, speeding up slow tests, consolidating shared fixtures and helpers, and improving readability and test architecture while preserving useful coverage.

Keep discovery read-only. Instruct each subagent to record a summary of concrete, actionable findings, with specific locations and rationale, in its own task for maintainer review.

### Triage and task splitting

A maintainer reviews the summary tasks to confirm which findings are valid and worth addressing, discarding false positives, speculative refactors, and low-value churn.

Because `tasks run` executes an entire task at a time, split the approved findings into smaller, focused tasks ordered by priority (for example, correctness and security fixes before performance optimizations and test cleanup, grouping closely related changes to reduce merge conflicts). Use this step to deduplicate overlapping findings reported by different subagents.

After creating the split tasks, close each original summary task with a comment listing the IDs and titles of the tasks split off from it, along with any findings intentionally deferred or rejected.

### Execution

Record the baseline commit (`HEAD`) on the target branch before running the split tasks so the final review has an exact commit range. Execute the split tasks in priority order, verifying each task with proportionate checks before it merges.

### Final review sweep

After all split tasks are complete, start a fresh session and perform a final review sweep over the cumulative diff from the recorded baseline commit to `HEAD`. Re-examine the combined changes across all audit dimensions (performance, security, other bugs, and test suite optimization) to catch regressions, missed call sites, cross-task inconsistencies, or remaining cleanup.

Capture any warranted follow-up actions as tasks and complete them before finalizing the sweep.

## Consequences

Dedicated, read-only subagent passes surface systemic issues across packages that incremental work misses, while maintainer triage filters out speculative churn. Splitting approved findings into small, prioritized tasks fits `tasks run`, keeps diffs reviewable, and isolates regressions; closing each summary task with links to its split tasks preserves traceability without leaving umbrella tickets open. Reviewing the cumulative diff in a fresh session catches cross-task interactions and missed follow-ups before closing out the audit.

The trade-offs are the agent cost of whole-codebase sweeps and the maintainer time needed to triage findings, sequence tasks, and verify results. Because sweeps are periodic rather than continuous, urgent security or correctness issues found during ordinary work should still be fixed immediately rather than waiting for the next sweep.
