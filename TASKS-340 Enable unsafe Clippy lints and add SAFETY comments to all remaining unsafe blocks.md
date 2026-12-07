# TASKS-340: Enable unsafe Clippy lints and add SAFETY comments to all remaining unsafe blocks

Status: merged
Topic: rust

## Description

## Description

Audit of `unsafe` on `rust` (`ca93c1f`) noted that `Cargo.toml` configures no `unsafe`-related Clippy lints and that `// SAFETY:` comments are mostly absent outside `src/safe_fs.rs`. Once unnecessary `unsafe` is removed and soundness issues are fixed (TASKS-334 through TASKS-339), we should enforce documentation and hygiene on every remaining `unsafe` block.

## Scope & Required Changes

- **Configure `unsafe` lints in `Cargo.toml`**:
  - Under `[lints.clippy]`, enable `undocumented_unsafe_blocks = "warn"` (and evaluate `multiple_unsafe_ops_per_block = "warn"` if practical without harming readability of multi-call POSIX sequences like `sigaction` setup).
  - Verify `bin/vet` (which runs `cargo clippy --all-targets`) fails or warns on any undocumented `unsafe` block in both `src/` and `tests/`.
- **Document all remaining `unsafe` blocks**:
  - Add concise, accurate `// SAFETY:` comments to every remaining `unsafe` block and `# Safety` doc sections to any remaining `unsafe fn` across `src/` and `tests/`.
  - Each `// SAFETY:` comment must state the concrete invariants upheld by the caller/surrounding code (FD validity/ownership, NUL-termination, async-signal-safety, non-reaped PID/PGID, etc.) rather than restating what the syscall does.

## Verification

- Run `bin/vet`, `bin/test`, and `bin/check-format` and confirm zero warnings across all targets.
