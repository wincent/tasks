# TASKS-527: Audit findings: documentation

Status: closed

## Description

Read-only documentation audit across `README.md`, `docs/usage/*.md`, `CONTRIBUTING.md`, `AGENTS.md`, in-app `--help` text in `src/cli/args.rs`, and factual drift in `docs/adrs/*.md` at `HEAD` `08cc973e3c9f20f30ba59afccfbea4fa6321a3d4` (excluding `CHANGES.md`, `UNLICENSE.md`, `hidden: true` commands, internal test seams, and superseded historical context).

User-facing documentation, contributor/agent guides, in-app `--help` text, and ADRs 0001-0014 are accurate, concise, properly formatted (zero hard-wrapped Markdown lines; `dprint check` and `bin/check-changelog` pass; all 111 Markdown links/anchors and all 38 ADR-referenced symbols verify), and consistent with the codebase. One low-severity factual drift item was found in ADR-0015:

- Low / Info: 1

## Low / Info

### 1. Post-sweep threshold drift in `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md` (`src/inspect.rs` crossed ~2,000 production lines)

- **Locations**: `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md:40` and `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md:48` (referencing `src/inspect.rs`, `status_and_index_audit`, `src/discovery.rs`, `src/safe_fs.rs`, and `src/sparse_merge.rs`).
- **Rationale**: Line 48 lists `src/inspect.rs` at `~1,486 production lines` (`status_and_index_audit` at `~332` lines on line 40) and explicitly singles out only `src/discovery.rs` (`~2,207 production lines, ~2,328 total`) as sitting above the ~2,000-line single-read threshold. Following commits `9912dcd`, `0476cb6`, `86ca342`, `7288599`, and `2bddec1` merged after the last ADR-0015 baseline refresh (`8fc1642`), `src/inspect.rs` grew to ~2,058 production lines (~2,637 total; `status_and_index_audit` is ~391 lines), crossing the ~2,000-line single-read threshold alongside `src/discovery.rs` (~2,395 production / ~2,516 total), while `src/safe_fs.rs` (~1,555 production / ~1,196 test) and `src/sparse_merge.rs` (~1,437 production) also grew. Although ADR-0015 notes that its metrics are baselines rather than hard invariants, the substantive claim that only `src/discovery.rs` exceeds the ~2,000-line single-read threshold is now out of date.
- **Recommended fix**: Update `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md` lines 40 and 48 so both `src/discovery.rs` (~2,395 production / ~2,516 total) and `src/inspect.rs` (~2,058 production / ~2,637 total) are noted as above the ~2,000-line single-read threshold, and refresh the adjacent `status_and_index_audit`, `src/safe_fs.rs`, and `src/sparse_merge.rs` figures in the same edit, keeping Markdown paragraphs unwrapped and verifying with `bin/check-format`.

## Verified Clean Areas

- **`README.md` vs `src/cli/args.rs`**: All 25 visible commands and one-line summaries match verbatim; Rust MSRV (`1.100.1`), supported targets, install commands, and relative links/anchors all verify.
- **`docs/usage/*.md`**: Repository `.tasks.yml` keys/defaults, XDG `config.yml` resolution, strict YAML subset rules, `models.aliases` thinking-level suffix handling, OSC 7501 `terminal.status` gating and `TASKS_TERMINAL_STATUS` precedence, and `/` -> U+2215 title rules all match current code.
- **`src/cli/args.rs` (`--help`)**: Every non-hidden command's `options` and `short_aliases` are documented in both `usage` and `details`, multi-line `usage` indents align, all `--help` lines stay within 80 columns, and behavioral contracts match implementation.
- **`CONTRIBUTING.md`, `AGENTS.md`, and `docs/adrs/0001`-`0014`**: All `bin/` scripts, tool prerequisites, pinned versions, release procedures, ADR-referenced symbols, `Cargo.toml` dependencies/features, `#![deny(unsafe_code)]` boundaries, and permitted POSIX/`libc` syscalls match `HEAD` `08cc973e3c9f20f30ba59afccfbea4fa6321a3d4`.

## Closed (2026-12-13T09:20:15Z)

Split into focused tasks:

- TASKS-547: Refresh post-sweep module line-count thresholds in ADR-0015 (Finding 1; scheduled in the final wave so metrics reflect the post-sweep codebase)

Rejected or deferred: None.
