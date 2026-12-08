# TASKS-396: Sync ADRs 0006, 0011, 0013, 0014, and 0015 with post-sweep codebase state

Status: merged

## Description

Follow-up from the final read-only audit review at `HEAD` `ab6f38f5c5f1f1e4357ff4fcc7668d37ed183367`. Schedule last (after `src/sys/fs.rs` and `tests/fixtures/mod.rs` follow-ups) so all cited invariants and attributes match the final codebase.

## References

- `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md:11-12,28,30,39-40,57,63`
- `docs/adrs/0014-unsafe-rust-posture.md:28,38`
- `docs/adrs/0013-rust-and-gitoxide-port.md:19,37`
- `docs/adrs/0006-periodic-technical-debt-sweeps.md:22-23,36-37`
- `docs/adrs/0011-test-suite-architecture-and-isolation.md:13,18,29`

## Problem

Five ADRs picked up factual drift from commits landed during the audit sweep (`5e0c456`, `6436ba0`, `72f68ee`, `faac985`, `a7382e5`, `ccb3ddd`, `dd9ff5e`, `ab6f38f`):

1. `ADR-0015`: line 57 still mandates `#![forbid(unsafe_code)]` in `src/main.rs` and confining `#[allow(unsafe_code)]` strictly to `src/sys/` and `tests/common/mod.rs`, contradicting `src/main.rs:1,24,34` and `ADR-0014:37`; lines 11-12, 39-40, and 63 still list deleted `src/cli/workflow.rs` and monolithic `src/store/mod.rs` as unsplit future candidates; line 30 cites stale line counts for `src/main.rs` and `src/lib.rs`, and lines 28 & 63 cite `tests/*.rs`.
2. `ADR-0014`: line 28's acceptable `*at` syscall list omits `readlinkat` and directory-FD iteration (`fdopendir`, `readdir`, `rewinddir`, `closedir`) added in `src/sys/fs.rs:178-328`; line 38 states `#![deny(unsafe_code)]` is in "every integration test file under `tests/`" rather than at integration crate roots (`tests/integration.rs` governing `tests/integration/*.rs`, and `tests/state_bare_relative_paths.rs`) and `tests/fixtures/mod.rs`.
3. `ADR-0013`: line 19 still lists removed `gix` features `worktree-mutation` and `encoding-western` (dropped in `5e0c456`), and line 37's approximate crate count reflects the pre-removal lockfile.
4. `ADR-0006`: lines 22-23 and 36-37 cite deleted `tests/build_version.rs` (moved to `tests/integration/build_version.rs`), cite `src/cli/args.rs` as an `allow(dead_code)` example (removed in `ccb3ddd`), and cite `tests/*.rs` instead of the consolidated `tests/integration.rs` (`tests/integration/*.rs`), `tests/fixtures/mod.rs`, and `tests/state_bare_relative_paths.rs` layout.
5. `ADR-0011`: lines 13, 18, and 29 still refer generically to `tests/*.rs` without mentioning `tests/fixtures/mod.rs` or the `tests/integration.rs` + standalone `tests/state_bare_relative_paths.rs` structure.

## Fix Approach

- Update `ADR-0015`, `ADR-0014`, `ADR-0013`, `ADR-0006`, and `ADR-0011` to match the verified post-sweep source code, `Cargo.toml`, `src/sys/fs.rs`, `src/main.rs`, and `tests/` layout (check whether `tests/fixtures/mod.rs` still has `#![allow(dead_code)]` at implementation time before editing ADR-0006).
- Preserve single-line Markdown paragraphs/list items (no hard wrapping) and ASCII quotes/apostrophes only.

## Verification

- Verify all cited file paths, symbols, `Cargo.toml` features, and `unsafe` attributes against `src/`, `tests/`, and `Cargo.toml`.
- `bin/check-format`
