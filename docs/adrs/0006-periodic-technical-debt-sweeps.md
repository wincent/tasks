# ADR-0006: Periodic technical debt sweeps

## Status

Accepted. This process is expected to evolve as we identify additional sweep dimensions and refine the instructions and prompt templates to improve signal.

## Context

Day-to-day changes touch only a narrow slice of the codebase. Over time, cross-cutting debt accumulates across packages: hot-path inefficiencies, security gaps, subtle correctness bugs, duplicated helpers, and test suites that grow slower or harder to maintain. Reviewing individual changes rarely reveals whole-codebase patterns, while attempting to fix everything in a single pass produces oversized diffs that are risky to review and poorly suited to `tasks run`, which executes an entire task at a time.

## Decision

Periodically, such as after a substantial body of changes, ahead of a release, or on a recurring cadence chosen by a maintainer, run a structured, multi-phase technical debt sweep across the entire codebase, coordinated through `tasks`. Update the sweep dimensions, procedural instructions, and prompt templates in this ADR as future audits show what yields useful findings and what creates noise.

### Discovery sweep

Launch read-only subagents in parallel to inspect the entire codebase, assigning one subagent to each audit dimension so every pass stays focused:

1. Performance improvements: algorithmic bottlenecks, unnecessary allocations, redundant I/O, subprocess, or cgo work, and inefficient hot paths.
2. Security concerns: trust boundaries, path and symlink handling, input validation, credential or privilege exposure, and unsafe interactions with Git, subprocesses, or C bindings. This complements the open-source leak reviews in [ADR-0001](0001-processes-for-ensuring-suitability-for-open-source.md) and [ADR-0003](0003-monitor-public-repository-for-leaks.md).
3. Other bugs: non-performance, non-security defects such as edge cases, error-handling mistakes, race conditions, and behavioral inconsistencies.
4. Test suite quality: ways to improve the test suite without increasing its cost, including removing duplicate or low-value coverage, speeding up slow tests, consolidating shared fixtures and helpers, and improving readability and test architecture while preserving useful coverage.

Keep discovery read-only. Have each subagent verify concrete, actionable findings with specific locations and rationale, and record each dimension's findings in its own summary task for maintainer review.

Prompt template:

```text
Perform a read-only audit of the entire codebase using one parallel subagent per dimension (do not modify any source files):

1. Performance improvements: algorithmic bottlenecks, unnecessary allocations, redundant I/O, subprocess, or cgo work, and inefficient hot paths.
2. Security concerns: trust boundaries, path and symlink handling, input validation, credential or privilege exposure, and unsafe interactions with Git, subprocesses, or C bindings.
3. Other bugs: non-performance, non-security correctness defects such as edge cases, error-handling mistakes, race conditions, and behavioral inconsistencies.
4. Test suite quality: ways to improve the test suite without increasing its cost, including removing duplicate or low-value coverage, speeding up slow tests, consolidating shared helpers and fixtures, and improving readability and test architecture while preserving useful coverage.

Instruct each subagent to verify every finding against actual source code, callers, and tests, and to exclude speculative refactors, style nits, already-handled cases, and unverified guesses. Each report should record the audited `HEAD` commit, group concrete actionable findings by severity or impact, and include exact file paths, line numbers or symbols, concise rationale, and a recommended fix.

Once the subagents report back, create one summary task per dimension (using `tasks create`) containing that dimension's findings so I can review them and split approved work into subtasks.
```

### Triage and task splitting

A maintainer reviews the summary tasks to confirm which findings are valid and worth addressing, discarding false positives, speculative refactors, and low-value churn.

Because `tasks run` executes an entire task at a time, split the approved findings into smaller, focused tasks ordered by priority (for example, correctness and security fixes before performance optimizations and test cleanup, grouping closely related changes to reduce merge conflicts). Use this step to deduplicate overlapping findings reported by different subagents.

After creating the split tasks, close each original summary task with a note listing the IDs and titles of the tasks split off from it, along with any findings intentionally deferred or rejected.

Prompt template (substitute `<SUMMARY_IDS>` and `<NONE_OR_LIST>`):

```text
Review summary tasks <SUMMARY_IDS> (for example, TASKS-81, TASKS-82, TASKS-83, TASKS-84) and split the approved findings into smaller, focused tasks suitable for `tasks run`, which executes one entire task at a time.

Exclude or defer the following findings: <NONE_OR_LIST>

When splitting the work:

- Deduplicate overlapping findings reported across multiple summary tasks.
- Group closely related changes in the same files or packages so tasks stay small, self-contained, and unlikely to conflict when merged.
- Order the new tasks by priority (security and high-severity correctness bugs first, then remaining bugs, performance improvements, and test suite cleanup).
- Give each task a clear title, exact file and symbol references, a concise problem statement, a concrete fix approach, and proportionate verification checks.

After creating all split tasks, close each original summary task with `tasks close` using a note that lists the IDs and titles of the tasks split off from it, along with any findings intentionally rejected or deferred and a brief reason. Finally, output the prioritized list of newly created task IDs and titles.
```

### Execution

Record the baseline commit (`git rev-parse HEAD`) on the target branch before running the split tasks so the final review has an exact commit range (`<BASELINE_REV>`). Execute the split tasks in priority order with `tasks run`, verifying each task with proportionate checks before it merges.

### Final review sweep

After all split tasks are complete, start a fresh session and perform a final review sweep over the cumulative diff from the recorded baseline commit to `HEAD`. Re-examine the combined changes across all audit dimensions (performance, security, other bugs, and test suite optimization) to catch regressions, missed call sites, cross-task inconsistencies, or remaining cleanup.

Capture any warranted follow-up actions as tasks and complete them before finalizing the sweep.

Prompt template (substitute `<BASELINE_REV>` and `<TASK_RANGE>`):

```text
Review the cumulative changes from `<BASELINE_REV>` to `HEAD` (`git log --oneline <BASELINE_REV>..HEAD` and `git diff <BASELINE_REV>..HEAD`), which were made in response to `<TASK_RANGE>` as part of a periodic technical debt audit covering:

- Performance improvements.
- Security concerns.
- Other (non-performance, non-security) bugs.
- Test suite optimizations (reducing cost and improving readability while preserving useful coverage and removing duplicate or low-value tests).

Perform a read-only final review sweep over the combined diff to identify any follow-up actions required before finalizing the audit. Specifically look for:

- Regressions, subtle bugs, or unintended behavioral changes introduced by the audit tasks.
- Incomplete fixes, missed call sites, unhandled edge cases, or sibling packages that were only partially updated.
- Cross-task inconsistencies, duplicated helpers, or conflicting patterns across commits.
- Remaining security, performance, or test-quality issues directly related to the changed areas.

Verify every concern against the current code and tests. Report only concrete, actionable follow-ups grouped by severity, with exact file paths, symbols or line numbers, impact, and a recommended fix. Do not modify files or create follow-up tasks yet so I can review and approve which items to file.
```

## Consequences

Dedicated, read-only subagent passes surface systemic issues across packages that incremental work misses, while maintainer triage filters out speculative churn. Splitting approved findings into small, prioritized tasks fits `tasks run`, keeps diffs reviewable, and isolates regressions; closing each summary task with links to its split tasks preserves traceability without leaving umbrella tickets open. Reviewing the cumulative diff in a fresh session catches cross-task interactions and missed follow-ups before closing out the audit.

The trade-offs are the agent cost of whole-codebase sweeps and the maintainer time needed to triage findings, sequence tasks, and verify results. Because sweeps are periodic rather than continuous, urgent security or correctness issues found during ordinary work should still be fixed immediately rather than waiting for the next sweep.
