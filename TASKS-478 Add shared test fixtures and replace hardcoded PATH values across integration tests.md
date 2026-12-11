# TASKS-478: Add shared test fixtures and replace hardcoded PATH values across integration tests

Status: blocked

## Description

Source: `TASKS-456` (Test Suite Findings 2, 5 foundation, 6 `PermissionsGuard`, and 8 `is_case_insensitive_fs`).

## Problem

1. Host-dependent hardcoded `PATH` values violate ADR-0011 portability and isolation: `tests/integration/presentation.rs:764` passes `PATH=/usr/bin:/bin` to test missing `pi` (fails if `pi` is installed in `/usr/bin`), `tests/integration/presentation.rs:781` and `tests/integration/tail.rs:52` hardcode macOS Homebrew paths (`/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin`), and `tests/integration/show_glow.rs` (6 sites) plus `tests/integration/checkout_worktree_sh.rs` (2 sites) repeat hardcoded `/usr/bin:/bin`.
2. Common fixture boilerplate is duplicated across integration test files: bare-repo + worktrees setup (4 copies, 3 spawning throwaway seed repos instead of `--orphan`), criss-cross DAG builder (~70 lines duplicated in `sparse_merge.rs` and `cleanup.rs` via ~17 `git` spawns instead of in-process `gix` plumbing per ADR-0011), trigger-on-substring `Write` wrappers (3 copies), `is_case_insensitive_fs` probing (2 inconsistent copies), and `TestEnv::new` duplicating `init_tasks_repo` (`tests/fixtures/mod.rs:1194-1228`).
3. `tests/integration/inspect.rs:1094-1119` (`permissions_guard_restores_nested_locked_dirs_on_panic`) tests `fixtures::PermissionsGuard` and belongs in `tests/fixtures/mod.rs`'s unit test module.

## Fix Approach

- In `tests/fixtures/mod.rs` (preserving `#![deny(unsafe_code)]`):
  - Add `pub fn prepend_path(dir: &Path) -> String` (reused by `TestEnv::path_env`).
  - Add shared `BareRepoWorktreesLayout` (using the faster `git worktree add --orphan -b main` pattern), an in-process `gix` `build_criss_cross_history` builder, a generic `TriggerWriter<F>` wrapper, and `pub fn is_case_insensitive_fs(dir: &Path) -> bool`.
  - Have `TestEnv::new` delegate to `init_tasks_repo` (eliminating drift).
  - Relocate `permissions_guard_restores_nested_locked_dirs_on_panic` from `tests/integration/inspect.rs:1094-1119` into `tests/fixtures/mod.rs`'s `#[cfg(test)] mod tests`.
- Replace `PATH=/usr/bin:/bin` at `tests/integration/presentation.rs:764` with an empty `TempDir`, and migrate `presentation.rs:781`, `tail.rs:52`, `show_glow.rs` (6 sites), and `checkout_worktree_sh.rs` (lines 83, 109-165 bare layout, 642) onto `fixtures::prepend_path` and `fixtures::BareRepoWorktreesLayout`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
