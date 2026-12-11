# TASKS-362: Audit findings: dead code and unused assets

Status: closed

## Description

Read-only dead code and unused assets audit of `src/`, `build.rs`, `tests/`, `bin/`, `.github/workflows/`, and `Cargo.toml` at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`, applying `docs/adrs/0005-minimize-dependency-footprint.md`, `docs/adrs/0008-security-trust-boundaries.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, and `docs/adrs/0011-test-suite-architecture-and-isolation.md`.

## Verdict

Found 14 verified actionable items: 1 unused `gix` Cargo feature pulling in unnecessary transitive crates, 1 block of `#[allow(dead_code)]`-suppressed unused help constants, 2 dead duplicate production implementations kept alive solely by tests (masking coverage of the real production paths), 9 dead `pub` functions/shims across `src/`, 3 unread `pub` struct fields, 3 unused methods hidden by `#![allow(dead_code)]` in `tests/common/mod.rs`, and 1 unused `pkg_version` parameter chain in `build.rs` / `src/build_version.rs`. CLI flags, config keys, `bin/` scripts, and `.github/workflows/` are clean.

## Verification Performed

- Exhaustive caller analysis across `src/`, `tests/`, and `build.rs` scanning 531 `pub`/`pub(crate)` declarations, 135 inherent methods, 270 `pub` struct fields, 61 `pub` enum variants, and all items in `tests/common/mod.rs` and `tests/*.rs`.
- Audited `Cargo.toml` feature graph via `cargo metadata` / `cargo tree` and verified `#[cfg(feature = "worktree-mutation")]` items in `gix` 0.91.0 registry source against all `src/` and `tests/` usages.
- Audited `src/cli/args.rs` vs `src/cli/mod.rs`, `src/config.rs`, `src/store/task.rs`, all 16 `bin/` scripts, and `.github/workflows/*`.

## Findings

### High Impact / Warning

1. **Unused `gix` feature `"worktree-mutation"` pulls in unnecessary transitive crates (ADR-0005)** (`Cargo.toml:15`)
   - **Rationale**: `"worktree-mutation"` enables `gix-worktree-state`, `io-close`, `gix-worktree/add`, and `gix-worktree/remove` (pulling in `dua-core` and the `crossbeam` family: `crossbeam`, `crossbeam-channel`, `crossbeam-deque`, `crossbeam-epoch`, `crossbeam-queue`). Zero call sites in `src/` or `tests/` use any `#[cfg(feature = "worktree-mutation")]` API (`gix::worktree::state`, `gix::worktree::add`, `gix::worktree::remove`, `Proxy::set_lock`, `Worktree::set_lock`, `PrepareCheckout`, or `checkout`). `src/worktrees.rs` and `src/inspect.rs` implement fail-closed worktree creation, checkout, and removal directly, and `"status"` is already listed separately at `Cargo.toml:18`. Additionally, `"encoding-western"` (`Cargo.toml:19`) is already implied by `"encoding-legacy"` (`Cargo.toml:20`), and `"excludes"`/`"attributes"` (`Cargo.toml:16-17`) are implied by `"merge"` (`Cargo.toml:14`).
   - **Recommended fix**: Remove `"worktree-mutation"` (and optionally redundant `"encoding-western"`) from `gix` features in `Cargo.toml` and refresh `Cargo.lock` so the unused crates are neither compiled nor included in release `THIRD-PARTY-NOTICES.txt`.

2. **Six unused help constants kept alive by `#[allow(dead_code)]` sentinels** (`src/cli/args.rs:107-144`, `845-854`)
   - **Rationale**: `QUERY_HELP_BODY` (line 107), `LISTING_HELP` (line 117), `MODEL_HELP` (line 129), `PROMPT_HELP` (line 137), `TOPIC_HELP` (line 140), and `WORKTREE_HELP` (line 144) are never referenced by `all_commands()` or any help formatter (their text was inlined into `CommandSpec.details`). Their only references are `#[allow(dead_code)] const _HELP_PARTS` (lines 845-852) and `#[allow(dead_code)] const _WORKTREE_HELP_REF` (lines 853-854).
   - **Recommended fix**: Delete the six unused help constants and both `#[allow(dead_code)]` sentinel constants (`_HELP_PARTS`, `_WORKTREE_HELP_REF`), or wire `CommandSpec.details` to reuse them directly.

3. **Dead duplicate hook runner `run_hook_if_present` kept alive only by tests** (`src/cli/workflow.rs:1088-1129`)
   - **Rationale**: Every production hook call in `src/cli/workflow.rs` (`pre-merge-commit`, `prepare-commit-msg`, `commit-msg`, and `post-merge` at lines 1539, 1548, 1555, 1834, and 5567) invokes `run_hook_if_present_streaming`. `run_hook_if_present` has zero production callers and duplicates ~40 lines of hook discovery and `ENOEXEC` `/bin/sh` fallback on top of `run_captured`. Consequently, the symlink, dangling-symlink, and `ENOEXEC` tests in `tests/cli_parity.rs:962-984` and `tests/coverage_holes.rs:370` exercise a dead duplicate instead of `run_hook_if_present_streaming`.
   - **Recommended fix**: Delete `run_hook_if_present` (or replace it with a thin delegation to `run_hook_if_present_streaming(..., &mut std::io::sink())`) and update `tests/cli_parity.rs` and `tests/coverage_holes.rs` to test `run_hook_if_present_streaming` directly.

4. **Dead duplicate cleanup discovery `find_cleanup_candidates` and `CleanupCandidate` kept alive only by tests** (`src/cli/workflow.rs:6587-6596`, `7565-7634`)
   - **Rationale**: Production `cmd_cleanup` invokes `run_cleanup` (`src/cli/workflow.rs:7454`), which implements its own candidate discovery and never calls `find_cleanup_candidates` or constructs `CleanupCandidate`. `find_cleanup_candidates` (~70 lines) and `CleanupCandidate` have zero production callers and are called only in `tests/coverage_holes.rs:490,661,677`, `tests/cli_parity.rs:908`, and `tests/hardening_regressions.rs:1917` (and `CleanupCandidate.tip`, `dest_ref`, and `dest_tip` are never read anywhere).
   - **Recommended fix**: Remove `CleanupCandidate` and `find_cleanup_candidates` and update those tests to assert against `run_cleanup(..., apply=false, ...)` so they exercise the production cleanup pipeline.

5. **Dead `pub fn` wrapper chain in `src/process.rs`** (`src/process.rs:915-947`)
   - **Rationale**: `run_interactive_detailed` (line 915) and `run_interactive` (line 941) have zero callers anywhere in `src/` or `tests/`. `run_interactive_with_files` (line 926) is called only by dead `run_interactive` (line 946). All production callers (`src/cli/mod.rs:1994`, `src/cli/workflow.rs:5730`) call `run_interactive_detailed_with_files` directly.
   - **Recommended fix**: Delete `run_interactive_detailed`, `run_interactive_with_files`, and `run_interactive`.

### Medium Impact / Warning (Genuinely Dead `pub` Functions and Shims)

6. **Dead `pub fn parse_command_args`** (`src/cli/args.rs:968-970`)
   - **Rationale**: Zero callers anywhere in `src/` or `tests/`; `src/cli/mod.rs` calls `parse_command_args_with_correction` directly.
   - **Recommended fix**: Delete `parse_command_args`.

7. **Dead `pub fn abbreviate_home`** (`src/cli/workflow.rs:6198-6200`)
   - **Rationale**: Zero callers anywhere in `src/` or `tests/`; callers use `HomeAbbreviator::new(...).abbreviate(...)` directly.
   - **Recommended fix**: Delete `abbreviate_home`.

8. **Dead `pub fn read_blob`** (`src/history.rs:683-689`)
   - **Rationale**: Zero callers anywhere in `src/` or `tests/`.
   - **Recommended fix**: Delete `read_blob`.

9. **Dead `pub fn TaskStore::next_task_number`** (`src/store/mod.rs:1206-1208`)
   - **Rationale**: Zero callers anywhere in `src/` or `tests/`; `TaskStore::create_task` calls private `self.next_task_number_at(cur_head)` directly.
   - **Recommended fix**: Delete `TaskStore::next_task_number`.

10. **Dead `pub fn TaskStore::task_updated_unix`** (`src/store/mod.rs:1794-1798`)
    - **Rationale**: Zero callers anywhere in `src/` or `tests/`; `src/cli/mod.rs` uses `TaskStore::task_history` and `TaskHistory::last_update` / `last_updates` directly.
    - **Recommended fix**: Delete `TaskStore::task_updated_unix`.

11. **Redundant intermediate shim `pub fn merge_task_with_presentation`** (`src/cli/workflow.rs:1992-2021`)
    - **Rationale**: Zero production callers and zero direct test callers. `cmd_merge` calls `merge_task_with_presentation_and_cwd` directly, while `merge_task_with_presentation` is called solely by the test helper `merge_task` (`src/cli/workflow.rs:1972`).
    - **Recommended fix**: Inline the `cwd` derivation into `merge_task` so it calls `merge_task_with_presentation_and_cwd` directly, and delete `merge_task_with_presentation`.

### Low Impact / Info

12. **Unread `pub` struct fields** (`src/discovery.rs:106`, `src/inspect.rs:29`, `src/cli/args.rs:84`)
    - **Rationale**: `OpenedRepository.via_dot_git` (`src/discovery.rs:106`), `HeadInfo.unborn` (`src/inspect.rs:29`), and `ParsedArgs.command` (`src/cli/args.rs:84`) are populated in struct literals but never read anywhere in `src/` or `tests/`.
    - **Recommended fix**: Remove these unread fields and their struct-literal assignments unless intentionally preserved for external crate callers.

13. **Unused methods under `#![allow(dead_code)]` in `tests/common/mod.rs`** (`tests/common/mod.rs:351`, `359`, `399`)
    - **Rationale**: `PidGuard::with_pids` (line 351), `PidGuard::extend` (line 359), and `ProcessGroupGuard::pids` (line 399) have zero callers across `src/` and `tests/`. (By contrast, `pty_size` and `pty_onlcr_enabled` are actively called by `src/lib.rs:48,51`.)
    - **Recommended fix**: Delete the three unused methods while retaining `#![allow(dead_code)]` on `tests/common/mod.rs` for per-test-crate inclusion.

14. **Unused `pkg_version` parameter chain in `build.rs` and `src/build_version.rs`** (`build.rs:11`, `src/build_version.rs:14,35,129`)
    - **Rationale**: `build.rs` reads `CARGO_PKG_VERSION` and plumbs `pkg_version` through `cargo_directives` -> `derive_build_version` -> `fallback_version(_pkg_version)`, where `_pkg_version` is discarded and `"(devel)"` is always returned.
    - **Recommended fix**: Drop the unused `pkg_version` parameter from `cargo_directives`, `derive_build_version`, `fallback_version`, `build.rs`, and `tests/build_version.rs` if `"(devel)"` is the permanent fallback.

## Audited Areas Confirmed Clean

- **CLI flags, options, and dispatch (`src/cli/args.rs`, `src/cli/mod.rs`)**: Every declared `CommandSpec` option is read via `.flag(...)` / `.value(...)`, every read option is declared, and every command spec maps to a live `dispatch()` arm.
- **Configuration keys (`src/config.rs`, `src/store/task.rs`)**: All parsed keys in user `config.yml` (`models.aliases`, `terminal.status`) and repo `.tasks.yml` (`prefix`, `default_target_branch`) are actively consumed.
- **Scripts in `bin/` (16 scripts)** and **`.github/workflows/` (`ci.yml`, `release.yml`, `actions.lock`)**: All scripts, action pins, and Rust toolchain (`1.100.1`) are live and consistent.
- **Other direct dependencies in `Cargo.toml`**: `libc`, `serde` (with `derive`), `serde_json`, and `tempfile` are all actively used.
- **Excluded per audit criteria**: Intentional ADR-0011 test/library seams (`OpenHooks`, `DiscoveryEnv`, `SignatureEnv`, `CliContext`, etc.), `#[path = ...]` includes, OS `cfg(...)` code, and ADR-0008/0010 fail-closed guards.

## Closed (2026-12-08T08:15:35Z)

Split all 14 verified findings from this dead-code and unused-assets audit into focused implementation tasks:

- `TASKS-375`: Harden internal FD ownership and BorrowedFd types in src/sys, src/terminal, and tests/common/mod.rs (Finding #13, grouped with `TASKS-359` Finding #6)
- `TASKS-376`: Remove unused gix worktree-mutation and redundant encoding-western features from Cargo.toml (Finding #1)
- `TASKS-377`: Remove dead duplicate hook and cleanup functions, unused shims, and redundant startup open in src/cli/workflow.rs (Findings #3, #4, #7, and #11, grouped with `TASKS-358` Finding #6)
- `TASKS-378`: Remove dead pub items, unread fields, suppressed help constants, and unused pkg_version chain across src/ and build.rs (Findings #2, #5, #6, #8, #9, #10, #12, and #14)

Rejected or deferred: none (redundant `"excludes"`/`"attributes"` in `Cargo.toml` remain optional to keep explicit in `TASKS-376` since they add zero extra crates, while `"worktree-mutation"` and `"encoding-western"` are removed).
