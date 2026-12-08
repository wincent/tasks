# TASKS-400: Expand ADR-0006 Dimension 4 to audit test organization, catch-all modules, and mega-tests

Status: merged

## Description

In the recent technical debt sweep (`TASKS-361`), Dimension 4 ("Test suite quality") caught host-env isolation bugs, flaky sleeps/PID polling, slow fixtures, and duplicated helpers, but missed major structural hygiene issues in `tests/integration/` (such as multi-subsystem catch-all modules like `coverage_holes.rs`, `hardening_regressions.rs`, `adversarial_chunk2.rs`, `adversarial_edge_cases.rs`, and `cli_parity.rs`, oversized 200-350 line multi-topic mega-tests, port-era module naming like `*_parity.rs` and `e2e_full_port.rs`, and duplicated PTY command-runner wrappers).

This happened because Dimension 4 in `docs/adrs/0006-periodic-technical-debt-sweeps.md` does not mention test organization or catch-all/mega-test hygiene, while the general discovery-sweep prompt warns against "an open-ended structural-refactoring pass" and "arbitrary file splits" — causing subagents to steer clear of test layout and cohesion altogether.

## References

- `docs/adrs/0006-periodic-technical-debt-sweeps.md` (Dimension 4 in both the Discovery sweep section and its prompt template, plus the general guardrail text)
- Prior context: `TASKS-361`, `TASKS-397`, `TASKS-399`

## Changes

Update `docs/adrs/0006-periodic-technical-debt-sweeps.md` so Dimension 4 ("Test suite quality") in both the explanatory list and the prompt template explicitly covers:

- Catch-all or grab-bag test modules that mix unrelated subsystems (such as historical regression, coverage, or port buckets) and should be decomposed into cohesive domain-focused modules or moved into `src/` unit tests.
- Oversized multi-topic mega-tests that bundle unrelated behaviors into a single `#[test]` function (hurting failure localization and per-test parallelism).
- Stale/misleading test module naming (such as leftover port-era suffixes) and residual duplicated test harness wrappers (e.g., per-file PTY runners or fixture boilerplate that belong in `tests/fixtures/mod.rs` or `tests/common/mod.rs`).
- Inconsistent test prerequisite handling (e.g., silent early-return skips vs. explicit failures for tools expected in the test environment).

Keep the existing anti-churn guardrail intact for production code (`src/`) and cohesive modules by clarifying that decomposing genuine catch-all test files and multi-topic mega-tests is distinct from arbitrary file splits or speculative indirection.

## Verification

- `bin/check-format` (confirm Markdown passes `dprint check` with unwrapped paragraphs/list items)
- Review `docs/adrs/0006-periodic-technical-debt-sweeps.md` to confirm both the prose description and prompt template stay consistent and concise.
