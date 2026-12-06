# ADR-0006: Periodic technical debt sweeps

## Status

Accepted. This process is expected to evolve as we identify additional sweep dimensions and refine the instructions and prompt templates to improve signal.

## Context

Day-to-day changes touch only a narrow slice of the codebase. Over time, cross-cutting debt accumulates across modules, scripts, workflows, and documentation: hot-path inefficiencies, security gaps, subtle correctness bugs, dead code and unused assets across module or crate boundaries, duplicated helpers, test suites that grow slower or harder to maintain, and user-facing Markdown or in-app `--help` text that drifts out of date, drops new behavior, or bloats away from a minimal, low-verbosity style. Reviewing individual changes rarely reveals whole-codebase patterns, while attempting to fix everything in a single pass produces oversized diffs that are risky to review and poorly suited to `tasks run`, which executes an entire task at a time.

## Decision

Periodically, such as after a substantial body of changes, ahead of a release, or on a recurring cadence chosen by a maintainer, run a structured, multi-phase technical debt sweep across the entire codebase, coordinated through `tasks`. Update the sweep dimensions, procedural instructions, and prompt templates in this ADR as future audits show what yields useful findings and what creates noise.

### Discovery sweep

Launch read-only subagents in parallel to inspect the entire codebase, assigning one subagent to each audit dimension so every pass stays focused:

1. Performance improvements: apply a strict cost-benefit bar aligned with [ADR-0013](0013-rust-and-gitoxide-port.md). Report only (a) genuine asymptotic or scaling cliffs (such as O(N^2) or O(total repo/history) work) on realistic user-facing paths, (b) human-noticeable measured latency bottlenecks on realistic workloads (not microseconds or single-digit milliseconds dwarfed by terminal I/O, Git hooks, signing tools, or spawning `pi`), or (c) pure simplifications (negative-complexity fixes) that delete redundant work without adding complexity. Exclude proposals that introduce `unsafe` code, custom binary parsers, or cross-module cache or state plumbing merely to shave single-digit milliseconds or allocations off already-fast, rare, or fallback paths. Returning zero findings is a good, expected outcome when nothing clears this bar.
2. Security concerns: trust boundaries, path and symlink handling, input validation, credential or privilege exposure, and unsafe interactions with Git, subprocesses, or `libc` syscalls. This builds on the standing trust-boundary invariants in [ADR-0008](0008-security-trust-boundaries.md) and complements the open-source leak reviews in [ADR-0001](0001-processes-for-ensuring-suitability-for-open-source.md) and [ADR-0003](0003-monitor-public-repository-for-leaks.md).
3. Other bugs: non-performance, non-security defects such as edge cases, error-handling mistakes, race conditions, and behavioral inconsistencies, including violations of the merge-concurrency and crash-safety invariants in [ADR-0009](0009-task-destinations-and-merge-concurrency.md) and [ADR-0010](0010-crash-safety-and-batched-durability.md).
4. Test suite quality: ways to improve the test suite without increasing its cost, including removing duplicate or low-value coverage, speeding up slow tests, consolidating shared fixtures and helpers, and keeping tests aligned with the isolation and parallelism architecture in [ADR-0011](0011-test-suite-architecture-and-isolation.md) while preserving useful coverage.
5. Dead code and unused assets: unused symbols (`pub` items in `src/` used only internally or by dead tests), dead test helpers in `tests/`, stale CLI flags, config keys, or unreachable shims; and unused scripts in `bin/`, stale steps or references in `.github/workflows/`, or unnecessary dependencies or features in `Cargo.toml` ([ADR-0005](0005-minimize-dependency-footprint.md), [ADR-0013](0013-rust-and-gitoxide-port.md)). Because `rustc` and `bin/vet` (`cargo clippy --all-targets -- -D warnings`) already catch private dead code, focus static inspection on `pub` library items, integration tests, scripts, workflows, and `Cargo.toml` features. Guard against false positives by checking OS-specific `cfg(...)` code, intentional test seams (`OpenHooks`, `DiscoveryEnv`, `SignatureEnv`, `CliContext`) from [ADR-0011](0011-test-suite-architecture-and-isolation.md), external/release/developer boundaries (`bin/` scripts called by `.github/workflows/ci.yml`, `.github/workflows/release.yml`, or developers, and documented CLI/JSON/exit-code contracts), and defensive fail-closed security or crash-safety guards ([ADR-0008](0008-security-trust-boundaries.md), [ADR-0010](0010-crash-safety-and-batched-durability.md)).
6. Documentation: audit in-repo Markdown (especially user-facing docs in `README.md` and `docs/usage/`, plus contributor and agent docs in `CONTRIBUTING.md` and `AGENTS.md`) and in-app `--help` text (`src/cli/args.rs`) for (a) out-of-date claims that contradict current code, CLI flags, defaults, config keys, exit codes, output formats, `bin/` scripts, paths, or cross-references, (b) style drift away from the repository's minimal, low-verbosity style, anchored to concrete signals such as duplicated explanations across `README.md`, `docs/usage/`, and `--help`, implementation details leaking into user-facing docs, accreted caveats or verbose phrasing where a single direct sentence suffices, or formatting/notation inconsistencies (including hard-wrapped Markdown), and (c) missing documentation for genuine user-facing or contributor-facing contracts (commands, flags, config keys, exit codes, or workflows absent where readers would look). Check `docs/adrs/` only for factual drift where stated invariants, file paths, symbols, or superseded decisions no longer match the codebase; do not apply the user-doc brevity bar to historical ADR context and rationale. Exclude `CHANGES.md` (checked by `bin/check-changelog`), `UNLICENSE.md`, internal test seams, subjective rewrites of already-crisp prose, and proposals to add new guides, tutorials, or internal-module documentation. Returning zero findings is a good outcome when docs are accurate and concise.

Keep discovery read-only. Have each subagent verify concrete, actionable findings with specific locations and rationale, and record each dimension's findings in its own summary task for maintainer review. Across all six dimensions, avoid adding an open-ended structural-refactoring pass: recommended fixes should preserve cohesive package and trust boundaries, respect [ADR-0005](0005-minimize-dependency-footprint.md) by avoiding unnecessary dependencies, and preserve `rg` grep-ability rather than proposing arbitrary file splits or speculative indirection.

Prompt template:

```text
Perform a read-only audit of the entire codebase using one parallel subagent per dimension (do not modify any source files):

1. Performance improvements: apply a strict cost-benefit bar aligned with `docs/adrs/0013-rust-and-gitoxide-port.md`. Report only (a) genuine asymptotic or scaling cliffs (such as O(N^2) or O(total repo/history) work) on realistic user-facing paths, (b) human-noticeable measured latency bottlenecks on realistic workloads (not microseconds or single-digit milliseconds dwarfed by terminal I/O, Git hooks, signing tools, or spawning `pi`), or (c) pure simplifications (negative-complexity fixes) that delete redundant work without adding complexity. Do not propose `unsafe` code, custom binary parsers, or cross-module cache or state plumbing merely to shave single-digit milliseconds or allocations off already-fast, rare, or fallback paths. Returning zero findings is a good, expected outcome when nothing clears this bar.
2. Security concerns: trust boundaries, path and symlink handling, input validation, credential or privilege exposure, and unsafe interactions with Git, subprocesses, or `libc` syscalls, verified against the standing invariants in `docs/adrs/0008-security-trust-boundaries.md`.
3. Other bugs: non-performance, non-security correctness defects such as edge cases, error-handling mistakes, race conditions, and behavioral inconsistencies, including merge-concurrency and crash-safety invariants in `docs/adrs/0009-task-destinations-and-merge-concurrency.md` and `docs/adrs/0010-crash-safety-and-batched-durability.md`.
4. Test suite quality: ways to improve the test suite without increasing its cost, including removing duplicate or low-value coverage, speeding up slow tests, consolidating shared helpers and fixtures, and keeping tests aligned with `docs/adrs/0011-test-suite-architecture-and-isolation.md` while preserving useful coverage.
5. Dead code and unused assets: unused `pub` symbols in `src/` kept alive only by dead tests; unused test helpers in `tests/`; stale CLI flags, config keys, or unreachable shims; and unused scripts in `bin/`, stale `.github/workflows/` references, or unnecessary entries or features in `Cargo.toml`. `rustc` and `cargo clippy` already reject private dead code, so focus on `pub` library boundaries, integration tests, scripts, and `Cargo.toml`. Do not flag OS-specific `cfg(...)` code, intentional test seams from `docs/adrs/0011-test-suite-architecture-and-isolation.md` (such as `OpenHooks`, `DiscoveryEnv`, `SignatureEnv`, and `CliContext`), external/release/developer boundaries (`bin/` scripts invoked by `.github/workflows/` or developers, and documented CLI/JSON/exit-code contracts), or defensive fail-closed guards from `docs/adrs/0008-security-trust-boundaries.md` and `docs/adrs/0010-crash-safety-and-batched-durability.md`.
6. Documentation: audit in-repo Markdown (especially user-facing docs in `README.md` and `docs/usage/`, plus `CONTRIBUTING.md` and `AGENTS.md`) and in-app `--help` text (`src/cli/args.rs`) for (a) out-of-date claims that contradict current code, CLI flags, defaults, config keys, exit codes, output formats, `bin/` scripts, paths, or cross-references, (b) style drift from the minimal, low-verbosity style, limited to concrete signals such as duplicated explanations across `README.md`, `docs/usage/`, and `--help`, implementation details leaking into user-facing docs, accreted caveats or verbose prose where a direct sentence suffices, or formatting/notation inconsistencies (including hard-wrapped Markdown), and (c) missing documentation for genuine user-facing or contributor-facing contracts (commands, flags, config keys, exit codes, or workflows absent where users would look). Check `docs/adrs/` only for factual drift where stated invariants, file paths, symbols, or superseded decisions no longer match the codebase; do not critique ADRs for user-doc brevity or historical context. Exclude `CHANGES.md`, `UNLICENSE.md`, internal test seams, subjective rewrites of already-crisp prose, and proposals to add new guides, tutorials, or internal-module documentation. Returning zero findings is a good outcome when docs are accurate and concise.

Instruct each subagent to verify every finding against actual source code, callers, and tests, and to exclude speculative refactors, style nits, already-handled cases, and unverified guesses. Recommended fixes must respect `docs/adrs/0005-minimize-dependency-footprint.md` (no unnecessary new dependencies), keep package and trust boundaries cohesive, and preserve `rg` grep-ability rather than proposing arbitrary file splits or speculative indirection. Each report should record the audited `HEAD` commit, group concrete actionable findings by severity or impact, and include exact file paths, line numbers or symbols, concise rationale, and a recommended fix.

Once the subagents report back, create one summary task per dimension (using `tasks create`) containing that dimension's findings so I can review them and split approved work into subtasks.
```

### Triage and task splitting

A maintainer reviews the summary tasks to confirm which findings are valid and worth addressing, discarding false positives, speculative refactors, low-value churn, subjective prose rewrites or over-documentation proposals, and performance findings whose permanent maintenance cost (`unsafe` code, custom caches, or cross-module coupling) outweighs real-world user benefit.

Because `tasks run` executes an entire task at a time, split the approved findings into smaller, focused tasks ordered by priority (for example, security and correctness fixes first, then dead-code removal, performance optimizations, test cleanup, and documentation updates; when dead-code removal overlaps with optimizing or reorganizing the same code, schedule dead-code removal ahead of those changes, schedule documentation updates after overlapping CLI, behavior, or dead-code changes so docs reflect the post-sweep code, and group closely related changes by package, doc area, or script area to reduce merge conflicts). Use this step to deduplicate overlapping findings reported by different subagents, keep package and trust boundaries cohesive, preserve `rg` grep-ability, and avoid introducing unnecessary dependencies ([ADR-0005](0005-minimize-dependency-footprint.md)).

After creating the split tasks, close each original summary task with a note listing the IDs and titles of the tasks split off from it, along with any findings intentionally deferred or rejected, and organize the prioritized split tasks into conflict-free parallel execution waves for `tasks run`.

Prompt template (substitute `<SUMMARY_IDS>` and `<NONE_OR_LIST>`):

```text
Review summary tasks <SUMMARY_IDS> (for example, TASKS-81, TASKS-82, TASKS-83, TASKS-84, TASKS-85, TASKS-86) and split the approved findings into smaller, focused tasks suitable for `tasks run`, which executes one entire task at a time.

Exclude or defer the following findings: <NONE_OR_LIST>

When splitting the work:

- Deduplicate overlapping findings reported across multiple summary tasks.
- Reject or defer subjective prose churn, over-documentation proposals, and performance findings whose permanent maintenance cost (`unsafe` code, custom caches, or cross-module coupling) outweighs real-world user benefit.
- Group closely related changes in the same files, modules, docs, or scripts (`src/`, `tests/`, `docs/`, top-level Markdown files, `bin/`, `.github/workflows/`, or `Cargo.toml`) so tasks stay small, self-contained, and unlikely to conflict when merged.
- Order the new tasks by priority (security and high-severity correctness bugs first, then remaining bugs, dead-code removal, performance improvements, test suite cleanup, and documentation updates; schedule dead-code removal ahead of optimizing or reorganizing the same code when findings overlap, and schedule documentation updates after overlapping CLI, behavior, or dead-code changes).
- Preserve cohesive package and trust boundaries, `rg` grep-ability, and the minimal dependency footprint in `docs/adrs/0005-minimize-dependency-footprint.md` rather than introducing speculative indirection or arbitrary file splits.
- Give each task a clear title, exact file and symbol references, a concise problem statement, a concrete fix approach, and proportionate verification checks.

After creating all split tasks, close each original summary task with `tasks close` using a note that lists the IDs and titles of the tasks split off from it, along with any findings intentionally rejected or deferred and a brief reason. Finally, output the prioritized list of newly created task IDs and titles grouped into conflict-free parallel execution waves for `tasks run`.
```

### Execution

Record the baseline commit (`git rev-parse HEAD`) on the target branch before running the split tasks so the final review has an exact commit range (`<BASELINE_REV>`). Execute the split tasks in priority order with `tasks run`, verifying each task with proportionate checks before it merges (including `bin/test` and `bin/vet`, `bin/check-format` when editing Markdown or Rust files, and `bin/test-release`, `bin/check-changelog`, and `bin/check-format`—or `bin/ci`—when changing `bin/`, release, or workflow files).

### Final review sweep

After all split tasks are complete, start a fresh session and perform a final review sweep over the cumulative diff from the recorded baseline commit to `HEAD`. Re-examine the combined changes across all audit dimensions (performance, security, other bugs, test suite quality, dead code and unused assets, and documentation) to catch regressions, missed call sites, cross-task inconsistencies, newly orphaned Rust helpers, types, scripts, or tests left behind by the sweep's own edits, accidental removal of OS-specific, test-seam, or script-referenced code, and documentation or `--help` drift introduced by the sweep's own changes. Also verify that the cumulative diff preserves standing invariants across [ADR-0005](0005-minimize-dependency-footprint.md) and [ADR-0008](0008-security-trust-boundaries.md) through [ADR-0013](0013-rust-and-gitoxide-port.md) without fracturing cohesive module or trust boundaries or hurting `rg` grep-ability.

Capture any warranted follow-up actions as tasks and complete them before finalizing the sweep.

Prompt template (substitute `<BASELINE_REV>` and `<TASK_RANGE>`):

```text
Review the cumulative changes from `<BASELINE_REV>` to `HEAD` (`git log --oneline <BASELINE_REV>..HEAD` and `git diff <BASELINE_REV>..HEAD`), which were made in response to `<TASK_RANGE>` as part of a periodic technical debt audit covering:

- Performance improvements.
- Security concerns.
- Other (non-performance, non-security) bugs.
- Test suite optimizations (reducing cost and improving readability while preserving useful coverage and removing duplicate or low-value tests).
- Dead code and unused assets across `src/`, `tests/`, `bin/`, `.github/workflows/`, and `Cargo.toml`.
- Documentation across in-repo Markdown (`README.md`, `docs/usage/`, `CONTRIBUTING.md`, `AGENTS.md`, and factual drift in `docs/adrs/`) and in-app `--help` text (`src/cli/args.rs`).

Perform a read-only final review sweep over the combined diff to identify any follow-up actions required before finalizing the audit. Specifically look for:

- Regressions, subtle bugs, or unintended behavioral changes introduced by the audit tasks.
- Incomplete fixes, missed call sites, unhandled edge cases, or sibling modules that were only partially updated.
- Newly orphaned Rust helpers, types, scripts, or tests left behind by the sweep's own edits, as well as accidental removal of OS-specific, test-seam, or script/workflow-referenced code.
- Documentation or `--help` drift left behind or introduced by the sweep's own edits (for example, CLI, flag, config, behavior, or script changes not reflected in `src/cli/args.rs`, `README.md`, `docs/usage/`, `CONTRIBUTING.md`, `AGENTS.md`, or `docs/adrs/`, or verbose/inconsistent doc additions).
- Regressions against standing invariants in `docs/adrs/0005-minimize-dependency-footprint.md` and `docs/adrs/0008-security-trust-boundaries.md` through `docs/adrs/0013-rust-and-gitoxide-port.md`, including unnecessary dependencies, weakened trust or crash-safety boundaries, fractured module ownership, or reduced `rg` grep-ability.
- Cross-task inconsistencies, duplicated helpers, or conflicting patterns across commits.
- Remaining security, performance, test-quality, dead-code, or documentation issues directly related to the changed areas.

Verify every concern against the current code and tests. Report only concrete, actionable follow-ups grouped by severity, with exact file paths, symbols or line numbers, impact, and a recommended fix. Do not modify files or create follow-up tasks yet so I can review and approve which items to file.
```

## Consequences

Dedicated, read-only subagent passes surface systemic issues (including cross-module and script dead code and unused assets, as well as documentation and `--help` drift) across the codebase that incremental work misses, while maintainer triage and standing ADR guardrails filter out speculative churn and preserve cohesive module and trust boundaries without adding an open-ended structural-refactoring sweep. Splitting approved findings into small, prioritized tasks fits `tasks run`, keeps diffs reviewable, and isolates regressions; closing each summary task with links to its split tasks preserves traceability without leaving umbrella tickets open. Reviewing the cumulative diff in a fresh session catches cross-task interactions, newly orphaned code, invariant drift, and missed follow-ups before closing out the audit.

The trade-offs are the agent cost of whole-codebase sweeps and the maintainer time needed to triage findings, sequence tasks, and verify results. Because sweeps are periodic rather than continuous, urgent security or correctness issues found during ordinary work should still be fixed immediately rather than waiting for the next sweep.

The other five dimensions (security, correctness bugs, test suite quality, dead code and unused assets, and documentation) remain evergreen as the codebase evolves, whereas performance is subject to diminishing returns once major asymptotic bottlenecks have been resolved. If these cost-benefit guardrails still produce low-ROI micro-optimization churn in future sweeps, the next step is moving performance out of the default sweep into an opt-in pass triggered only by major new workflows, new data paths, or measured regressions.
