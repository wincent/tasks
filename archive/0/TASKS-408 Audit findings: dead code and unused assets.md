# TASKS-408: Audit findings: dead code and unused assets

Status: closed

## Description

Read-only dead-code and unused-asset audit of `src/`, `build.rs`, `tests/`, `bin/`, `.github/workflows/`, and `Cargo.toml` at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`, evaluated against `docs/adrs/0011-test-suite-architecture-and-isolation.md`, `docs/adrs/0008-security-trust-boundaries.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, and `docs/adrs/0005-minimize-dependency-footprint.md`.

## Verdict

The codebase is very clean overall. Found 2 verified dead-code items (`warning`) in `src/` (both hidden from `rustc`/`clippy` by `pub` library-crate visibility), while `build.rs`, `tests/`, `bin/`, `.github/workflows/`, and `Cargo.toml` have zero verified dead code or unused assets.

## Verification Performed

- Confirmed clean working tree at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.
- Static call-graph, `pub`-item, struct-field, enum-variant, `allow(dead_code)`, CLI-flag, config-key, script-helper, workflow, and `Cargo.toml` feature audit across all 793 production functions in `src/`, `build.rs`, `tests/`, all 16 `bin/` scripts, `.github/workflows/*`, and `Cargo.toml` / `cargo metadata`.

## Findings

### Medium Impact / Warning

1. **Dead `RefTransaction::close`, `RefTransaction.closed`, and unreachable `RefTxError::Closed`** (`src/transactions.rs:209,228,252,581-584,607-611`)
   - **Rationale**: `RefTransaction::close(&mut self)` (lines 607-611) has zero callers anywhere in `src/` or `tests/`; every caller either consumes the transaction via `commit(mut self)` or relies on `Drop` to release `_guard_locks` and `prepared`. Because `commit(mut self)` takes `self` by value and `close(&mut self)` is never called, `self.closed` (line 252) is always `false` on entry to `commit()`, making the `if self.closed { return Err(RefTxError::Closed); }` branch (lines 581-584) and `RefTxError::Closed` (lines 209, 228) completely unreachable with zero references across `src/` and `tests/`. This is a leftover from the Go `transaction.go` port where pointer-receiver `Close()` could precede `Commit()`.
   - **Recommended fix**: Remove `RefTransaction::close(&mut self)`, the `closed: bool` field on `RefTransaction` (and its initialization in `RefTransaction::prepare`), the `if self.closed` check and `self.closed = true;` assignment in `RefTransaction::commit`, and `RefTxError::Closed` with its `Display` arm. Rust's by-value `commit(mut self)` and RAII `Drop` already guarantee single-commit and lock-cleanup semantics.

2. **Dead `StateLock::path` accessor and unused `StateLock.path` field kept alive only by a self-assertion** (`src/state.rs:24,172,183,197,249-251,968`)
   - **Rationale**: `StateLock::path(&self) -> &Path` (lines 249-251) has zero production callers in `src/` and zero callers in `tests/` (`tests/integration.rs`, `tests/fixtures/mod.rs`, `tests/state_bare_relative_paths.rs`). The owned `path: PathBuf` field (line 24, allocated at lines 172, 183, and 197) is never read anywhere else on `StateLock` (the struct does not derive `Debug`), and its sole caller in the repository is a single self-test assertion at `src/state.rs:968` (`assert_eq!(held.path(), lock_path.as_path());`).
   - **Recommended fix**: Remove `StateLock::path(&self)`, the `path: PathBuf` field on `StateLock`, the three `path.to_path_buf()` allocations in `try_exclusive`, `try_shared`, and `acquire_with_timeout`, and the `held.path()` assertion at `src/state.rs:968` (keeping the surrounding `acquire_with_timeout` `LockError::Busy` test intact).

## Audited Areas Verified Clean

- **`tests/common/mod.rs` (`#![allow(dead_code)]`)**: Zero dead items across the two crates that include it (`src/lib.rs` unit tests and `tests/integration.rs`); `#![allow(dead_code)]` is required only because each crate uses a different subset of helpers.
- **`tests/fixtures/mod.rs`, `tests/integration/*.rs`, `tests/state_bare_relative_paths.rs`**: No dead helpers, no `#[ignore]` tests, and no `#![allow(dead_code)]` suppressions.
- **Intentional library/test seams**: Verified live callers for `OpenHooks`, `DiscoveryEnv`, `SignatureEnv`, `CliContext`, and all `pub` workflow/store test seams (`RunResult.raw_os_error`, `TaskUpdate.commit`, etc.).
- **`build.rs` and `src/build_version.rs`**: All 6 items and private helpers are live and covered by `build.rs` and `tests/integration/build_version.rs`.
- **CLI flags, config keys, and dispatch shims**: All declared subcommands, options, short aliases, rejected flags, user config keys (`models.aliases`, `terminal.status`), and `.tasks.yml` keys (`prefix`, `default_target_branch`, `task_branch_prefix`) are live.
- **`bin/` (16 scripts) and `.github/workflows/` (`ci.yml`, `release.yml`, `actions.lock`)**: Every script, internal helper function, workflow step, toolchain version (`1.100.1`), and locked action entry is live and consistent.
- **`Cargo.toml`**: Direct dependencies (`gix`, `libc`, `serde`, `serde_json`, dev `tempfile`) and all 9 `gix` features match ADRs 0005 and 0013 and are exercised by production code and tests.

## Closed (2026-12-10T11:47:28Z)

Split all findings into a focused implementation task:

- `TASKS-422`: Remove dead RefTransaction::close/RefTxError::Closed and StateLock::path (Findings 1 and 2)

Rejected/deferred: None.
