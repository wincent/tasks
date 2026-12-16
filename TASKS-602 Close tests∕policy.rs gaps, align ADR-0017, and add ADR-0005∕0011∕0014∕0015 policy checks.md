# TASKS-602: Close tests/policy.rs gaps, align ADR-0017, and add ADR-0005/0011/0014/0015 policy checks

Status: blocked

## Description

### Problem

Reviewing `TASKS-597` and `TASKS-599` surfaced four concrete gaps in the new policy checks and documentation, plus five high-leverage repository invariants that can be enforced deterministically inside `tests/policy.rs` with zero new dependencies:

1. `build.rs` lacks `#![deny(unsafe_code)]` and is not scanned by `tests/policy.rs`.
2. `docs/adrs/0017-deterministic-guardrails-over-markdown-guidance.md` still describes Layer 2 as a `bin/check-policy` script wired directly into `bin/ci` and `.github/workflows/ci.yml`, rather than the Rust `tests/policy.rs` integration test target (automatically run by `bin/test`, with `bin/check-policy` as a fast standalone entry point).
3. Four legacy bare `assert!(open_fail_closed(...).is_err())` sites in `tests/integration/discovery.rs` (`L227`, `L344`, `L781`, `L792`) remain allowlisted in `tests/policy.rs:1501`.
4. Additional ADR invariants — ADR-0005's minimal dependency list, ADR-0014's `unsafe extern "C"` boundary and broader `dirent.d_name` reference ban, ADR-0011's RAII `TempDir` and `#[ignore]` hygiene, suppression ratchets for `too_many_arguments`/`too_many_lines`, and ADR-0015's dead public test-seam hygiene — are not yet checked mechanically.

### Desired behavior

- **Close gaps in existing checks and docs**:
  - Add `#![deny(unsafe_code)]` at the top of `build.rs`, and include `build.rs` in `policy_crate_roots_deny_unsafe_code`, `policy_unsafe_code_allowlist`, `policy_unsafe_send_sync_allowlist`, and `policy_no_dirent_d_name_as_ptr`.
  - Update `docs/adrs/0017-deterministic-guardrails-over-markdown-guidance.md` so Layer 2 accurately describes `tests/policy.rs` (zero-dependency Rust policy tests executed automatically by `bin/test` in `bin/ci` and `.github/workflows/ci.yml`, with `bin/check-policy` as the fast standalone wrapper). Keep Markdown paragraphs and list items unwrapped (single line each) and use ASCII quotes/apostrophes only.
  - Tighten the four bare `open_fail_closed(...).is_err()` assertions in `tests/integration/discovery.rs` (`L227`, `L344`, `L781`, `L792`) to unwrap the error via `.unwrap_err()` and assert the specific rejection reason substring, then remove `LEGACY_BARE_OPEN_FAIL_CLOSED_IS_ERR` from `tests/policy.rs` so zero bare sites are permitted anywhere in `tests/`.
  - Tighten existing rules in `tests/policy.rs`:
    - Broaden `check_no_d_name_as_ptr` to reject *any* `.d_name.` method call or non-`raw` reference creation over `.d_name` (such as `&(*entry).d_name` or `&mut (*entry).d_name`), while continuing to allow `(&raw const (*entry).d_name)` / `(&raw mut (*entry).d_name)`.
    - Accept `#![forbid(unsafe_code)]` as well as `#![deny(unsafe_code)]` in `has_crate_root_deny_unsafe_code`.
    - Make `check_production_line_budgets` fail on stale `TRUST_BOUNDARY_ALLOWLIST` entries if an allowlisted module drops to or below `NORMAL_PROD_LINE_CAP`, matching the self-pruning behavior of the other allowlists.
- **Add new deterministic policy checks to `tests/policy.rs` (each with focused synthetic self-tests covering both violations and non-violations / comments / string literals)**:
  1. **ADR-0005 dependency allowlist (`Cargo.toml`)**: parse `[dependencies]` and `[dev-dependencies]` in `Cargo.toml` and assert exact membership against explicit allowlists (`dependencies`: `gix`, `libc`, `serde`, `serde_json`; `dev-dependencies`: `tempfile`), failing on both newly added un-allowlisted crates and stale allowlist entries.
  2. **ADR-0014 `extern` block allowlist**: detect `extern "..." { ... }` / `unsafe extern "..." { ... }` foreign-function blocks across `src/`, `tests/`, and `build.rs` (excluding `extern "C" fn` callback definitions such as signal handlers in `src/sys/signal.rs`) and allowlist only `src/sys/mod.rs` (exact count 1), failing on unauthorized or stale entries.
  3. **ADR-0011 test isolation rules**:
     - Reject `env::temp_dir(` / `std::env::temp_dir(` inside `tests/` (excluding `tests/policy.rs` self-tests) and inside `#[cfg(test)]` blocks in `src/` (enforcing RAII `tempfile::TempDir`).
     - Allowlist `#[ignore]` / `#[ignore = "..."]` attributes across `src/` and `tests/` (currently only 1 entry in `tests/integration/store_listing_history.rs`), failing on unauthorized or stale entries.
  4. **Suppression ratchets (`clippy::too_many_arguments` and `clippy::too_many_lines`)**: enforce exact per-file count ratchets across `src/` and `tests/` for both lint suppressions (counting `#[allow(...)]` and `#[expect(...)]`), failing if a count increases or drops below the recorded ratchet so suppressions cannot creep silently and are pruned as refactors land.
  5. **ADR-0015 dead public test-seam detector**: scan crate-public `pub fn` items under `src/` (strictly `pub fn`, excluding `pub(crate)`, `pub(super)`, items inside non-`pub` modules like `pub(crate) mod sys`, and `#[cfg(test)]` items) and verify every such `pub fn` is referenced by name in `src/main.rs` or `tests/` (with an explicit, self-pruning allowlist only if any genuine external/library-only `pub fn` exists). If a `pub fn` is only called within `src/`, prompt narrowing it to `pub(crate)` / `pub(super)` or removing dead wrappers.

### Invariants

- All checks in `tests/policy.rs` remain zero-dependency Rust using the existing lexer/helpers, fast (<1s via `bin/check-policy`), and strictly `#![deny(unsafe_code)]`.
- If `tests/policy.rs` grows unwieldy, keep helpers modular and readable (remember `bin/vet` enforces `too_many_lines = 220` on `tests/policy.rs` too!).

### Verification

- Run `bin/check-policy`, `bin/test`, `bin/vet`, and `bin/check-format`.
