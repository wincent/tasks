# TASKS-548: Tighten ADR-0006 audit thresholds, triage pruning, ADR-0015 snapshot framing, and AGENTS.md test hygiene

Status: merged

## Description

## Problem

Consecutive technical debt sweeps under `docs/adrs/0006-periodic-technical-debt-sweeps.md` exhibit diminishing-returns churn and two self-feeding loops even in dimensions that have otherwise reached steady state:

- **`tasks run` mega-test loop**: Workers implementing bug/security fixes frequently append 200-400-line multi-`TempDir` `#[test]` functions to the nearest existing integration test file (`tests/integration/{discovery,inspect,merge_hooks,merge_signing_and_sync}.rs`), which the next sweep's Dimension 4 audit then flags for decomposition.
- **Unbounded audit prompts**: Only Dimensions 1 and 6 in `docs/adrs/0006-periodic-technical-debt-sweeps.md` state that returning zero findings is a good outcome. Dimension 4 uses relative criteria ("slow tests", "oversized mega-tests", "overloaded modules", "residual boilerplate") with no objective thresholds, Dimension 5 drifts into flagging active test-only `pub` wrappers and minor module-visibility narrowing once genuinely dead code reaches zero, and Dimension 6 flags routine post-edit line-count drift in `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md`.
- **Permissive triage**: Prompt 2 (`Triage and task splitting`) defaults to turning nearly every reported finding (including `info`-level hardening and minor surface-hygiene items) into a full `tasks run` task unless the maintainer explicitly lists exclusions in `<NONE_OR_LIST>`.

## Fix Approach

- **`AGENTS.md`**: Add one concise bullet instructing agents writing tests to place new tests in the matching domain module and avoid packing multiple independent `TempDir`/repository scenarios into a single oversized `#[test]` function (breaking the mega-test feedback loop).
- **`docs/adrs/0006-periodic-technical-debt-sweeps.md`** (both the `Decision` narrative and the prompt templates):
  - Add an explicit *"Returning zero findings is a good, expected outcome when nothing clears this bar."* statement to Dimensions 2, 3, 4, and 5 (matching Dimensions 1 and 6).
  - Anchor Dimension 4 to objective thresholds rather than relative comparisons: focus on ADR-0011 isolation/parallelism violations, flaky or wall-clock-sleep tests, single `#[test]` functions taking >2s or serializing >=3 independent `TempDir`/repo setups, overloaded catch-all modules (>2,500 lines mixing distinct domains), and non-trivial harness boilerplate duplicated across >=3 files.
  - Restrict Dimension 5 strictly to genuinely unreachable/unused code, scripts, workflows, or Cargo dependencies/features, explicitly excluding active test-only `pub` convenience wrappers and minor module-visibility narrowing unless they diverge from or mask production behavior.
  - Clarify in Dimension 6 that point-in-time baseline metrics and module line-count snapshots in ADRs (such as ADR-0015) are excluded from factual-drift checks.
  - Update Prompt 2 (`Triage and task splitting`) so the triage step proactively rejects or defers `info`-level / low-ROI hardening and surface-hygiene findings whose marginal benefit does not justify another `tasks run` commit and review cycle, rather than filing tasks for everything not explicitly listed in `<NONE_OR_LIST>`.
- **`docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md`**: Note explicitly that the line-count figures in `Concrete application and current candidates` and `Deliberate counterexamples` are point-in-time baseline snapshots rather than living metrics to refresh on every sweep.
- Keep all Markdown paragraphs and list items unwrapped (single lines) and preserve concise, ASCII-quote-only prose. (Note: schedule after `TASKS-547` finishes if running alongside `TASKS-528..547`, since both touch ADR-0015.)

## Verification

- `bin/check-format`
