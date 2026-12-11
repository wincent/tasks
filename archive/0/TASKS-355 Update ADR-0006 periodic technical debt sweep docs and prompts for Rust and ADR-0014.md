# TASKS-355: Update ADR-0006 periodic technical debt sweep docs and prompts for Rust and ADR-0014

Status: merged

## Description

Update `docs/adrs/0006-periodic-technical-debt-sweeps.md` (both prose and prompt templates) so the periodic technical debt sweep aligns with the Rust codebase and ADR-0014 before the first post-port sweep:

1. Wire in `docs/adrs/0014-unsafe-rust-posture.md` and exclude superseded `docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md`:
   - Dimension 1 (Performance, lines 19 and 33): reference ADR-0014 alongside ADR-0013 for the prohibition on `unsafe` micro-optimizations.
   - Dimension 2 (Security, lines 20 and 34): reference ADR-0014 alongside ADR-0008 so the security subagent explicitly audits the `src/sys/` and `tests/common/mod.rs` `unsafe` boundaries (`#![deny(unsafe_code)]`), verifies that `// SAFETY:` justifications actually hold, checks async-signal safety, and flags `libc` calls replaceable by safe `std` APIs at MSRV `1.100.1`.
   - Dimension 4 (Test suite quality, lines 22 and 36): note ADR-0014 so test-helper consolidation preserves `#![deny(unsafe_code)]` on `tests/*.rs` and keeps test `unsafe` helpers confined to `tests/common/mod.rs`.
   - Final review sweep (lines 78 and 100): replace "ADR-0008 through ADR-0013" (which erroneously includes superseded ADR-0012 and omits ADR-0014) with ADR-0005, ADR-0008 through ADR-0011, ADR-0013, and ADR-0014.

2. Tighten Dimension 5 (Dead code and unused assets, lines 23, 37, 64, and 91) for Rust crate layout:
   - Clarify that because `src/lib.rs` is a library crate, `rustc` does not warn on `pub` items with zero callers anywhere (not only those kept alive by dead tests) or on items suppressed by `#[allow(dead_code)]` / `#![allow(dead_code)]` (e.g., `tests/common/mod.rs` and `src/cli/args.rs`). Distinguish genuinely dead `pub` items (zero callers or dead-test-only callers) from internally used `pub` items and intentional library/test seams used by `tests/*.rs`.
   - Include `build.rs` in the audited file list (`src/`, `build.rs`, `tests/`, `bin/`, `.github/workflows/`, `Cargo.toml`) and add a false-positive guardrail for `#[path = ...]` includes (`src/build_version.rs` included by `build.rs` and `tests/build_version.rs`, and `tests/common/mod.rs` included by `src/lib.rs` and `tests/*.rs`).

3. Restore the `hidden: true` command exclusion in Dimension 6 (Documentation, lines 24 and 38) so internal commands like `__run-detached` (`src/cli/args.rs`) are not flagged as undocumented.

4. Clean up leftover Go `package` terminology to `module` in lines 26, 40, 49 (twice), and 66.

Verification:

- Confirm all referenced ADR links, file paths, and symbols resolve cleanly.
- Run `bin/check-format` and verify no hard-wrapped Markdown or non-ASCII smart quotes were introduced.
