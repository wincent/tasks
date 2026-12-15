# TASKS-526: Audit findings: dead code and unused assets

Status: closed

## Description

Read-only dead-code and unused-asset audit across `src/`, `build.rs`, `tests/`, `bin/`, `.github/workflows/`, and `Cargo.toml` at `HEAD` `08cc973e3c9f20f30ba59afccfbea4fa6321a3d4`, respecting `docs/adrs/0005-minimize-dependency-footprint.md`, `docs/adrs/0008-security-trust-boundaries.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, `docs/adrs/0011-test-suite-architecture-and-isolation.md`, and `docs/adrs/0013-rust-and-gitoxide-port.md`.

Exhaustive static verification across all 460 `pub` items, 119 `pub` impl methods, 249 `pub` struct fields, 65 `pub` enum variants, all `pub use` re-exports, all 904 production functions, `tests/common/mod.rs` and `tests/fixtures/mod.rs`, all 19 CLI options and 25 subcommands, all 17 `bin/` scripts, `.github/workflows/{ci,release}.yml` + `actions.lock`, and `Cargo.toml` found **zero** completely dead `pub` items, **zero** dead helpers under `#![allow(dead_code)]`, **zero** stale CLI flags/config keys/scripts/workflows, and **zero** unnecessary dependencies or `gix` features. Three surface-hygiene findings were verified where test-only `pub` code or redundant module exports remain compiled unconditionally into the library/release binary:

- Medium impact (warning): 1
- Low impact (info): 2

## Medium Impact

### 1. Test-only store bootstrapper (`TaskStore::init`) and duplicated YAML formatter compiled unconditionally into the release binary

- **Locations**: `src/store/bootstrap.rs:217` (`TaskStore::init`, ~140 lines) and `src/store/task.rs:424` (`format_repo_config`), `src/store/task.rs:441` (`format_yaml_scalar`), `src/store/task.rs:468` (`needs_yaml_quoting`) (~90 lines).
- **Rationale**: `tasks init` (`cmd_init` at `src/cli/mod.rs:973`) only calls `TaskStore::ensure_checkout`; creating `refs/heads/tasks` and `.tasks.yml` from scratch is intentionally a manual Git workflow (`docs/usage/getting-started.md`). Reachability analysis from `src/main.rs` confirms zero production callers of `TaskStore::init` or `format_repo_config` (and its two private helpers `format_yaml_scalar` and `needs_yaml_quoting`, which also duplicate the YAML quoting logic in `src/config.rs:144-205`). All 38 callers of `TaskStore::init` live in unit and integration tests (`src/store/*.rs`, `src/cli/workflow/cleanup.rs`, `tests/fixtures/mod.rs`, `tests/integration/*.rs`), and `format_repo_config` is only called by `TaskStore::init` (`src/store/bootstrap.rs:301`) and its own unit test (`src/store/task.rs:1752`). Unlike narrow ADR-0011 injection seams (`DiscoveryEnv`, `SignatureEnv`, `OpenHooks`, `CliContext`), this is ~230 lines of non-trivial code shipped in the release binary solely for test bootstrapping and library-level testing.
- **Recommended fix**: Decide explicitly whether `TaskStore::init` and `format_repo_config` are intended public library APIs. If kept in `src/` as a supported library/test seam (for example, to preserve direct unit testing of init obstruction/admin-dir preflights), share the YAML scalar quoting helper with `src/config.rs` instead of maintaining two copies. Otherwise, move test repo bootstrapping out of production code into `tests/fixtures/mod.rs` (note that `#[cfg(test)]` in `src/` is not visible to `tests/integration.rs`).

## Low Impact

### 2. Nine thin test-only `pub` convenience wrappers in `src/` have zero production callers

- **Locations**: `src/cli/workflow/cleanup.rs:1025` (`apply_cleanup`, 9 test callers; production calls `run_cleanup`), `src/cli/workflow/merge.rs:1152` (`merge_task`, 12 test callers; production calls `merge_task_with_presentation_and_cwd`), `src/cli/workflow/parallel.rs:367` (`launch_parallel_runs`, 11 test callers; production calls `launch_parallel_runs_with_stdout_status`), `src/cli/workflow/status.rs:368, 87` (`build_status_report`, 3 test callers, and `StatusReportResult::joined_error`, only called by `build_status_report`; production calls `build_status_report_with_errors`), `src/cli/workflow/worktrees.rs:687` (`find_task_worktree`, 5 test callers; production calls `find_checkout`), `src/cli/workflow/watch.rs:382` (`WatchStateCollector::new`, 5 test callers; production calls `WatchStateCollector::with_scope`), `src/inspect.rs:1808` (`remove_worktree`, 7 test callers; production calls `remove_worktree_with_cwd`/`remove_worktree_with_config`), `src/store/crud.rs:350` (`TaskStore::commit_changes`, 12 test callers; production uses domain-specific commit methods over `commit_spec_locked`), and `src/worktrees.rs:555` (`add_detached_worktree_with_committer`, 14 test callers; production calls `add_detached_worktree_with_committer_and_config`).
- **Rationale**: None of these functions are dead (each is called by active tests in `tests/integration/*.rs`), and several are re-exported from `src/cli/workflow/mod.rs`. However, because `src/lib.rs` is a library crate, `rustc`/`clippy` do not flag `pub` wrappers when production callers move to richer entrypoints, creating a gradual risk of test coverage exercising legacy shims rather than production entrypoints.
- **Recommended fix**: Keep `TaskStore::commit_changes` and `add_detached_worktree_with_committer` (which wrap internal/private helpers) if desired as narrow library test seams, and optionally move the pure default-argument shims (`apply_cleanup`, `merge_task`, `launch_parallel_runs`, `build_status_report`, `find_task_worktree`, `WatchStateCollector::new`, `remove_worktree`) into `tests/fixtures/mod.rs` delegating to the canonical production entrypoints.

### 3. Redundant `pub mod task;` export in `src/store/mod.rs`

- **Location**: `src/store/mod.rs:8` (`pub mod task;` alongside `src/store/mod.rs:20` `pub use task::*;`).
- **Rationale**: Zero integration tests in `tests/` reference `tasks::store::task::...`. The only path-qualified reference in the entire repository is `src/cli/args.rs:4` (`use crate::store::task::{parse_number, valid_status, valid_topic};`), while `src/cli/mod.rs:22` already imports those items from `crate::store::...`. This mirrors the `pub mod history;` -> `mod history;` narrowing already performed in commit `d7913ed`.
- **Recommended fix**: Update `src/cli/args.rs:4` to `use crate::store::{parse_number, valid_status, valid_topic};` and narrow `pub mod task;` in `src/store/mod.rs:8` to `mod task;` while preserving `pub use task::*;`.

## Verified Clean Areas

- **Zero-caller `pub` items**: Zero `pub` items, methods, fields, enum variants, or re-exports have zero callers or dead-test-only callers.
- **Intentional ADR-0011/0015 test seams**: `derive_build_version_isolated`, `watch_status_with_clock`, `watch_status_scoped_with_clock`, `watch_status_loop`, `watch_status_loop_with_status`, `TaskUpdate.commit`, `OpenHooks`, `DiscoveryEnv`, `SignatureEnv`, and `CliContext` are all actively used.
- **`allow(dead_code)` suppressions**: The sole suppression is `#![allow(dead_code)]` at `tests/common/mod.rs:1` (required because it is included by both `src/lib.rs` and `tests/integration.rs` with disjoint helper subsets); every helper in `tests/common/mod.rs` is actively called.
- **`build.rs`, `tests/`, CLI/config/shims, `bin/`, `.github/workflows/`, and `Cargo.toml`**: All scripts, shell/awk/Perl functions, CLI flags/subcommands, `.tasks.yml`/`config.yml` keys, compatibility shims (`legacy_session`, `legacy_gpg_program`), workflow action pins, direct dependencies, and `gix` features are active and required.

## Closed (2026-12-13T09:20:15Z)

Split into focused tasks:

- TASKS-536: Deduplicate YAML scalar quoting in src/store/task.rs and narrow redundant pub mod task (Finding 1 [YAML quoting deduplication] and Finding 3)
- TASKS-537: Move test-only default-argument shims out of src/ into tests/fixtures/mod.rs (Finding 2 [7 pure default-argument shims])

Rejected or deferred:

- Finding 1 (removing `TaskStore::init` and `format_repo_config` from `src/`): intentionally retained as shared library/test-bootstrapping APIs because both `src/` unit tests and `tests/integration/` call `TaskStore::init` (and `src/` unit tests cannot import `tests/fixtures/mod.rs`); the duplicated YAML scalar quoting helper is deduplicated in TASKS-536.
- Finding 2 (removing `TaskStore::commit_changes` and `add_detached_worktree_with_committer` from `src/`): intentionally retained as narrow library test seams wrapping internal/private helpers.
