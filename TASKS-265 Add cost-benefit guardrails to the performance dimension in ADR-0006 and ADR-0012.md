# TASKS-265: Add cost-benefit guardrails to the performance dimension in ADR-0006 and ADR-0012

Status: active

## Description

After the `v0.8.0` technical debt sweep (`TASKS-227` through `TASKS-263`), most major asymptotic bottlenecks (`EditTree`, `TreeChanges`, `CommittedTopics`, `MergeCleanIntoIndex`, `ScanSummaries`, `cleanup`) have been fixed. Without an explicit cost-benefit gate, `docs/adrs/0006-periodic-technical-debt-sweeps.md` currently invites a dedicated performance subagent to report micro-optimizations, cross-package state plumbing, or additional C/cgo code that trade permanent complexity and bug surface for single-digit millisecond gains on already-fast or cold paths.

For now, keep all 5 dimensions in the default sweep (Option B) while adding strict cost-benefit guardrails to the performance dimension, the triage step, and `docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md`.

## Fix Approach

- Update `docs/adrs/0006-periodic-technical-debt-sweeps.md`:
  - Tighten Dimension 1 (`Performance improvements`) in both the prose description and the discovery prompt template to enforce an explicit cost-benefit bar:
    - Report only: (1) genuine asymptotic/scaling cliffs (such as O(N^2) or O(total repo/history) work) on realistic user-facing paths, (2) human-noticeable measured latency bottlenecks on realistic workloads (not microseconds or single-digit milliseconds dwarfed by terminal I/O, Git hooks, signing tools, or spawning `pi`), or (3) pure simplifications / negative-complexity fixes that delete redundant work without adding complexity.
    - Explicitly exclude proposing new C/cgo code, custom binary parsers, manual slab/memory management, or cross-package cache/state plumbing merely to shave single-digit milliseconds or allocations off already-fast or rare/fallback paths.
    - Explicitly instruct the subagent that returning zero findings is a good, expected outcome when nothing clears the cost-benefit bar.
  - Update the `Triage and task splitting` section and prompt template to call out rejecting or deferring performance findings whose permanent maintenance cost (C/cgo surface, custom caches, cross-package coupling) outweighs real-world user benefit, and to include conflict-free parallel execution groups/waves in the output list for `tasks run`.
  - Update `internal/git/utf8.h` in Dimension 5 (`Dead code and unused assets`) to `internal/git/*.h` (covering both `utf8.h` and `raw_tree.h`).
  - Note in `Consequences` (or `Decision`) that the other four dimensions (security, correctness bugs, test suite quality, dead code and unused assets) are evergreen, whereas performance is subject to diminishing returns; if tightening the prompt (Option B) still generates low-ROI churn in future sweeps, the next step is moving performance out of the default sweep into an opt-in pass triggered only by major new workflows or measured regressions (Option A).
- Update `docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md`:
  - Tighten the "Avoid speculative C rewrites" bullet to explicitly rule out adding new C hot paths or custom binary parsers for single-digit millisecond wins or cold/fallback paths, keeping ADR-0006 and ADR-0012 aligned.
- Respect Markdown formatting conventions (no hard-wrapped paragraphs or list items, ASCII quotes and apostrophes only).

## Future Option (Not Implemented Yet)

- **Option A (deferred fallback)**: If future sweeps show that keeping a dedicated performance subagent in the default 5-dimension sweep still nudges agents toward marginal micro-optimizations despite the Option B guardrails, split ADR-0006 into a 4-dimension evergreen default sweep (security, correctness bugs, test suite quality, dead code) plus a separate opt-in performance prompt template run only after major new data paths/workflows or real-world slowness.

## Verification

- Run `bin/check-format`.
- Review `git diff docs/adrs/` to confirm ADR-0006 and ADR-0012 remain concise, consistent, and free of hard-wrapped lines or smart quotes.
