# TASKS-486: Update ADR-0014 syscall inventory for renameat/linkat and refresh ADR-0015 size baselines

Status: merged

## Description

Follow-up from the final review sweep (`55e1ca0953b0b2fa67491daac9321424a455da28..676d9b2838f8f8289abefc73da80f94a1a551a05`, `TASKS-459`..`TASKS-483`).

## Problem

1. `TASKS-460` (`57a1f74`) added safe `pub(crate)` wrappers around `libc::renameat` and `libc::linkat` in `src/sys/fs.rs:344-390` (re-exported in `src/sys/mod.rs:17-18`), but `docs/adrs/0014-unsafe-rust-posture.md:28` still enumerates only `openat`, `mkdirat`, `fstatat`, `readlinkat`, `unlinkat`, `symlinkat`, and `fdopendir`/`readdir`/`rewinddir`/`closedir`.
2. Following the sweep (and `safe_fs.rs` deduplication), the approximate post-split size snapshots cited in `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md` (notably `src/discovery.rs`, `src/safe_fs.rs`, `src/inspect.rs`, and `src/cli/workflow/mod.rs`) have shifted slightly.

## Fix Approach

- Add `renameat` and `linkat` to the permitted directory-FD `*at` syscall list in `docs/adrs/0014-unsafe-rust-posture.md:28`.
- Refresh the approximate production/total line-count snapshots in `docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md` against current `src/` files without changing ADR rationale or hard-wrapping Markdown paragraphs.

## Verification

- `bin/check-format`
