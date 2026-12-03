# ADR-0006: Periodic technical debt sweeps

## Status

Accepted. This process is expected to evolve as we identify additional sweep dimensions and refine the instructions and prompt templates to improve signal.

## Context

Day-to-day changes touch only a narrow slice of the codebase. Over time, cross-cutting debt accumulates across packages, cgo helpers, scripts, and workflows: hot-path inefficiencies, security gaps, subtle correctness bugs, dead code and unused assets across package or build boundaries, duplicated helpers, and test suites that grow slower or harder to maintain. Reviewing individual changes rarely reveals whole-codebase patterns, while attempting to fix everything in a single pass produces oversized diffs that are risky to review and poorly suited to `tasks run`, which executes an entire task at a time.

## Decision

Periodically, such as after a substantial body of changes, ahead of a release, or on a recurring cadence chosen by a maintainer, run a structured, multi-phase technical debt sweep across the entire codebase, coordinated through `tasks`. Update the sweep dimensions, procedural instructions, and prompt templates in this ADR as future audits show what yields useful findings and what creates noise.

### Discovery sweep

Launch read-only subagents in parallel to inspect the entire codebase, assigning one subagent to each audit dimension so every pass stays focused:

1. Performance improvements: apply a strict cost-benefit bar aligned with [ADR-0012](0012-in-process-libgit2-and-c-hot-paths.md). Report only (a) genuine asymptotic or scaling cliffs (such as O(N^2) or O(total repo/history) work) on realistic user-facing paths, (b) human-noticeable measured latency bottlenecks on realistic workloads (not microseconds or single-digit milliseconds dwarfed by terminal I/O, Git hooks, signing tools, or spawning `pi`), or (c) pure simplifications (negative-complexity fixes) that delete redundant work without adding complexity. Exclude proposals that introduce new C/cgo code, custom binary parsers, manual slab or memory management, or cross-package cache or state plumbing merely to shave single-digit milliseconds or allocations off already-fast, rare, or fallback paths. Returning zero findings is a good, expected outcome when nothing clears this bar.
2. Security concerns: trust boundaries, path and symlink handling, input validation, credential or privilege exposure, and unsafe interactions with Git, subprocesses, or C bindings. This builds on the standing trust-boundary invariants in [ADR-0008](0008-security-trust-boundaries.md) and complements the open-source leak reviews in [ADR-0001](0001-processes-for-ensuring-suitability-for-open-source.md) and [ADR-0003](0003-monitor-public-repository-for-leaks.md).
3. Other bugs: non-performance, non-security defects such as edge cases, error-handling mistakes, race conditions, and behavioral inconsistencies, including violations of the merge-concurrency and crash-safety invariants in [ADR-0009](0009-task-destinations-and-merge-concurrency.md) and [ADR-0010](0010-crash-safety-and-batched-durability.md).
4. Test suite quality: ways to improve the test suite without increasing its cost, including removing duplicate or low-value coverage, speeding up slow tests, consolidating shared fixtures and helpers, and keeping tests aligned with the isolation, in-process fixture, and parallelism architecture in [ADR-0011](0011-test-suite-architecture-and-isolation.md) while preserving useful coverage.
5. Dead code and unused assets: unused unexported symbols (functions, types, constants, struct fields, and methods) within packages; unused exported symbols across `internal/`; dead production helpers kept alive only by tests for that dead code; unused `static` C helpers, macros, struct fields, or wrappers in `internal/git` cgo blocks and `internal/git/*.h`; unused test helpers or fixtures in `internal/testutil/`, `internal/gittest/`, and package-level `*_test.go` files; stale CLI flags, config keys, or unreachable shims; and unused scripts in `bin/`, stale steps or references in `.github/workflows/`, or unnecessary entries in `go.mod` ([ADR-0005](0005-minimize-dependency-footprint.md)). Because the Go compiler already rejects unused local variables and imports while `bin/vet` (`go vet ./...`) does not flag package-level or cross-package dead code, focus static inspection on package-level, cross-package, cgo, and script boundaries. Guard against false positives by checking build-tagged and OS-specific code (`//go:build darwin`, `//go:build linux`, and `#ifdef __APPLE__` in cgo); distinguishing orphaned production helpers from intentional test seams such as `state.DisableSyncForTesting`, `cli.IO.Env`, and in-process fixture helpers (`EditTree`, `WriteCommit`) from [ADR-0011](0011-test-suite-architecture-and-isolation.md); verifying cgo references (`C.<fn>` and included headers) and external, release, or developer boundaries (`bin/` scripts called by `.github/workflows/ci.yml`, `.github/workflows/release.yml`, or developers, attribution files in `licenses/`, and documented CLI/JSON/exit-code contracts); and excluding interface-satisfying methods, signature-required unused parameters, and defensive fail-closed security or crash-safety guards ([ADR-0008](0008-security-trust-boundaries.md), [ADR-0010](0010-crash-safety-and-batched-durability.md)).

Keep discovery read-only. Have each subagent verify concrete, actionable findings with specific locations and rationale, and record each dimension's findings in its own summary task for maintainer review. Across all five dimensions, avoid adding an open-ended structural-refactoring pass: recommended fixes should preserve cohesive package and trust boundaries, respect [ADR-0005](0005-minimize-dependency-footprint.md) by avoiding unnecessary dependencies, and preserve `rg` grep-ability rather than proposing arbitrary file splits or speculative indirection.

Prompt template:

```text
Perform a read-only audit of the entire codebase using one parallel subagent per dimension (do not modify any source files):

1. Performance improvements: apply a strict cost-benefit bar aligned with `docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md`. Report only (a) genuine asymptotic or scaling cliffs (such as O(N^2) or O(total repo/history) work) on realistic user-facing paths, (b) human-noticeable measured latency bottlenecks on realistic workloads (not microseconds or single-digit milliseconds dwarfed by terminal I/O, Git hooks, signing tools, or spawning `pi`), or (c) pure simplifications (negative-complexity fixes) that delete redundant work without adding complexity. Do not propose new C/cgo code, custom binary parsers, manual slab or memory management, or cross-package cache or state plumbing merely to shave single-digit milliseconds or allocations off already-fast, rare, or fallback paths. Returning zero findings is a good, expected outcome when nothing clears this bar.
2. Security concerns: trust boundaries, path and symlink handling, input validation, credential or privilege exposure, and unsafe interactions with Git, subprocesses, or C bindings, verified against the standing invariants in `docs/adrs/0008-security-trust-boundaries.md`.
3. Other bugs: non-performance, non-security correctness defects such as edge cases, error-handling mistakes, race conditions, and behavioral inconsistencies, including merge-concurrency and crash-safety invariants in `docs/adrs/0009-task-destinations-and-merge-concurrency.md` and `docs/adrs/0010-crash-safety-and-batched-durability.md`.
4. Test suite quality: ways to improve the test suite without increasing its cost, including removing duplicate or low-value coverage, speeding up slow tests, consolidating shared helpers and fixtures, and keeping tests aligned with `docs/adrs/0011-test-suite-architecture-and-isolation.md` while preserving useful coverage.
5. Dead code and unused assets: unused unexported symbols within packages; unused exported symbols across `internal/`; dead production helpers kept alive only by tests for that dead code; unused `static` C helpers, macros, struct fields, or wrappers in `internal/git` cgo blocks and `internal/git/*.h`; unused test helpers or fixtures in `internal/testutil/`, `internal/gittest/`, and package-level `*_test.go` files; stale CLI flags, config keys, or unreachable shims; and unused scripts in `bin/`, stale `.github/workflows/` references, or unnecessary entries in `go.mod`. Go already rejects unused local variables and imports, so focus on package-level, cross-package, cgo, and script boundaries. Do not flag build-tagged or OS-specific code (`//go:build darwin`, `//go:build linux`, `#ifdef __APPLE__`) that is unused only on the host OS, intentional test seams from `docs/adrs/0011-test-suite-architecture-and-isolation.md` (such as `state.DisableSyncForTesting`, `cli.IO.Env`, `EditTree`, and `WriteCommit`), cgo symbols referenced via `C.<fn>` or included headers, external/release/developer boundaries (`bin/` scripts invoked by `.github/workflows/` or developers, `licenses/`, and documented CLI/JSON/exit-code contracts), interface-satisfying methods, signature-required unused parameters, or defensive fail-closed guards from `docs/adrs/0008-security-trust-boundaries.md` and `docs/adrs/0010-crash-safety-and-batched-durability.md`.

Instruct each subagent to verify every finding against actual source code, callers, and tests, and to exclude speculative refactors, style nits, already-handled cases, and unverified guesses. Recommended fixes must respect `docs/adrs/0005-minimize-dependency-footprint.md` (no unnecessary new dependencies), keep package and trust boundaries cohesive, and preserve `rg` grep-ability rather than proposing arbitrary file splits or speculative indirection. Each report should record the audited `HEAD` commit, group concrete actionable findings by severity or impact, and include exact file paths, line numbers or symbols, concise rationale, and a recommended fix.

Once the subagents report back, create one summary task per dimension (using `tasks create`) containing that dimension's findings so I can review them and split approved work into subtasks.
```

### Triage and task splitting

A maintainer reviews the summary tasks to confirm which findings are valid and worth addressing, discarding false positives, speculative refactors, low-value churn, and performance findings whose permanent maintenance cost (added C/cgo surface, custom caches, or cross-package coupling) outweighs real-world user benefit.

Because `tasks run` executes an entire task at a time, split the approved findings into smaller, focused tasks ordered by priority (for example, security and correctness fixes first, then dead-code removal, performance optimizations, and test cleanup; when dead-code removal overlaps with optimizing or reorganizing the same code, schedule dead-code removal ahead of those changes, and group closely related changes by package or script area to reduce merge conflicts). Use this step to deduplicate overlapping findings reported by different subagents, keep package and trust boundaries cohesive, preserve `rg` grep-ability, and avoid introducing unnecessary dependencies ([ADR-0005](0005-minimize-dependency-footprint.md)).

After creating the split tasks, close each original summary task with a note listing the IDs and titles of the tasks split off from it, along with any findings intentionally deferred or rejected, and organize the prioritized split tasks into conflict-free parallel execution waves for `tasks run`.

Prompt template (substitute `<SUMMARY_IDS>` and `<NONE_OR_LIST>`):

```text
Review summary tasks <SUMMARY_IDS> (for example, TASKS-81, TASKS-82, TASKS-83, TASKS-84, TASKS-85) and split the approved findings into smaller, focused tasks suitable for `tasks run`, which executes one entire task at a time.

Exclude or defer the following findings: <NONE_OR_LIST>

When splitting the work:

- Deduplicate overlapping findings reported across multiple summary tasks.
- Reject or defer performance findings whose permanent maintenance cost (added C/cgo surface, custom caches, or cross-package coupling) outweighs real-world user benefit.
- Group closely related changes in the same files, packages, or scripts (`cmd/`, `internal/`, `bin/`, `.github/workflows/`, or `go.mod`) so tasks stay small, self-contained, and unlikely to conflict when merged.
- Order the new tasks by priority (security and high-severity correctness bugs first, then remaining bugs, dead-code removal, performance improvements, and test suite cleanup; schedule dead-code removal ahead of optimizing or reorganizing the same code when findings overlap).
- Preserve cohesive package and trust boundaries, `rg` grep-ability, and the minimal dependency footprint in `docs/adrs/0005-minimize-dependency-footprint.md` rather than introducing speculative indirection or arbitrary file splits.
- Give each task a clear title, exact file and symbol references, a concise problem statement, a concrete fix approach, and proportionate verification checks.

After creating all split tasks, close each original summary task with `tasks close` using a note that lists the IDs and titles of the tasks split off from it, along with any findings intentionally rejected or deferred and a brief reason. Finally, output the prioritized list of newly created task IDs and titles grouped into conflict-free parallel execution waves for `tasks run`.
```

### Execution

Record the baseline commit (`git rev-parse HEAD`) on the target branch before running the split tasks so the final review has an exact commit range (`<BASELINE_REV>`). Execute the split tasks in priority order with `tasks run`, verifying each task with proportionate checks before it merges (including `bin/test` and `bin/vet`, `bin/test-release`, `bin/check-changelog`, and `bin/check-format`—or `bin/ci`—when changing `bin/`, release, or workflow files, and `-race` plus `GOEXPERIMENT=cgocheck2` when touching cgo boundaries per [ADR-0012](0012-in-process-libgit2-and-c-hot-paths.md)).

### Final review sweep

After all split tasks are complete, start a fresh session and perform a final review sweep over the cumulative diff from the recorded baseline commit to `HEAD`. Re-examine the combined changes across all audit dimensions (performance, security, other bugs, test suite quality, and dead code and unused assets) to catch regressions, missed call sites, cross-task inconsistencies, newly orphaned Go or C helpers, types, scripts, or tests left behind by the sweep's own edits, or accidental removal of OS-specific (`darwin`/`linux`), cgo, test-seam, or script-referenced code. Also verify that the cumulative diff preserves standing invariants across [ADR-0005](0005-minimize-dependency-footprint.md) and [ADR-0008](0008-security-trust-boundaries.md) through [ADR-0012](0012-in-process-libgit2-and-c-hot-paths.md) without fracturing cohesive package or trust boundaries or hurting `rg` grep-ability.

Capture any warranted follow-up actions as tasks and complete them before finalizing the sweep.

Prompt template (substitute `<BASELINE_REV>` and `<TASK_RANGE>`):

```text
Review the cumulative changes from `<BASELINE_REV>` to `HEAD` (`git log --oneline <BASELINE_REV>..HEAD` and `git diff <BASELINE_REV>..HEAD`), which were made in response to `<TASK_RANGE>` as part of a periodic technical debt audit covering:

- Performance improvements.
- Security concerns.
- Other (non-performance, non-security) bugs.
- Test suite optimizations (reducing cost and improving readability while preserving useful coverage and removing duplicate or low-value tests).
- Dead code and unused assets across `cmd/`, `internal/`, `bin/`, `.github/workflows/`, and `go.mod`.

Perform a read-only final review sweep over the combined diff to identify any follow-up actions required before finalizing the audit. Specifically look for:

- Regressions, subtle bugs, or unintended behavioral changes introduced by the audit tasks.
- Incomplete fixes, missed call sites, unhandled edge cases, or sibling packages that were only partially updated.
- Newly orphaned Go or C helpers, types, scripts, or tests left behind by the sweep's own edits, as well as accidental removal of OS-specific (`darwin`/`linux`), cgo, test-seam, or script/workflow-referenced code.
- Regressions against standing invariants in `docs/adrs/0005-minimize-dependency-footprint.md` and `docs/adrs/0008-security-trust-boundaries.md` through `docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md`, including unnecessary dependencies, weakened trust or crash-safety boundaries, fractured package ownership, or reduced `rg` grep-ability.
- Cross-task inconsistencies, duplicated helpers, or conflicting patterns across commits.
- Remaining security, performance, test-quality, or dead-code issues directly related to the changed areas.

Verify every concern against the current code and tests. Report only concrete, actionable follow-ups grouped by severity, with exact file paths, symbols or line numbers, impact, and a recommended fix. Do not modify files or create follow-up tasks yet so I can review and approve which items to file.
```

## Consequences

Dedicated, read-only subagent passes surface systemic issues (including cross-package, cgo, and script dead code and unused assets) across the codebase that incremental work misses, while maintainer triage and standing ADR guardrails filter out speculative churn and preserve cohesive package and trust boundaries without adding an open-ended structural-refactoring sweep. Splitting approved findings into small, prioritized tasks fits `tasks run`, keeps diffs reviewable, and isolates regressions; closing each summary task with links to its split tasks preserves traceability without leaving umbrella tickets open. Reviewing the cumulative diff in a fresh session catches cross-task interactions, newly orphaned code, invariant drift, and missed follow-ups before closing out the audit.

The trade-offs are the agent cost of whole-codebase sweeps and the maintainer time needed to triage findings, sequence tasks, and verify results. Because sweeps are periodic rather than continuous, urgent security or correctness issues found during ordinary work should still be fixed immediately rather than waiting for the next sweep.

The other four dimensions (security, correctness bugs, test suite quality, and dead code and unused assets) remain evergreen as the codebase evolves, whereas performance is subject to diminishing returns once major asymptotic bottlenecks have been resolved. If these cost-benefit guardrails still produce low-ROI micro-optimization churn in future sweeps, the next step is moving performance out of the default sweep into an opt-in pass triggered only by major new workflows, new data paths, or measured regressions.
