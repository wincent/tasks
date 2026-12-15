# TASKS-583: Scope ADR-0006 post-sweep review to regressions and add a complexity budget

Status: active

## Description

## Problem

In `docs/adrs/0006-periodic-technical-debt-sweeps.md`, the `Final review sweep` prompt asks reviewers to re-audit all six dimensions broadly and look for any "remaining security, performance, test-quality, dead-code, or documentation issues directly related to the changed areas." Combined with the lack of an explicit complexity budget during triage and review, this turned the recent sweep into multi-round recursive churn (21 sweep tasks -> 13 R1 follow-ups -> 13 R2 follow-ups) where reviewing a hardening diff repeatedly produced larger second-order hardening diffs and bespoke `gix` bypass subsystems.

## Fix Approach

Update both the `Decision` narrative and the prompt templates in `docs/adrs/0006-periodic-technical-debt-sweeps.md`:

- **Scope the final review sweep tightly and cap recursion:** Narrow `Final review sweep` (both prose and prompt template) to concrete follow-ups required before closing the audit: (a) regressions or unintended behavioral changes introduced by the sweep, (b) unmet acceptance criteria or missed call sites from the sweep's own tasks, (c) CI, cross-platform, or portability breaks, and (d) genuine user-facing bugs directly exposed by the changes. Explicitly exclude second-order hardening of new defenses ("hardening the hardening"), theoretical micro-TOCTOU escalations outside [ADR-0008](0008-security-trust-boundaries.md)'s threat model, and new scope unrelated to regressions. Cap post-sweep follow-ups to a single regression pass unless a follow-up commit itself introduces a concrete regression or CI failure.
- **Add an explicit complexity budget across Discovery, Triage, and Final Review:** State that when fixing an audit finding would require bypassing `gix` high-level APIs with a custom parallel subsystem, adding OS-specific kernel/filesystem indirection, introducing >300-500 lines of new production plumbing, or adding production hook/thread-local test seams, triage must treat it as an architectural trade-off requiring explicit maintainer sign-off (or a simpler fail-closed alternative / upstream issue) rather than filing a routine sweep task.
- **Align Dimension 2 (Security) and cadence guidance:** Reference [ADR-0008](0008-security-trust-boundaries.md)'s explicit non-goals in Dimension 2 so discovery subagents do not report out-of-scope same-UID syscall-racing findings, and note that sweeps are meant to be spaced across meaningful feature work or releases rather than run back-to-back on their own output.
- Keep all Markdown paragraphs and list items unwrapped (single lines) and use plain ASCII quotes.

## Verification

- `bin/check-format`
