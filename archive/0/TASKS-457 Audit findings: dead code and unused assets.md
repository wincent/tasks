# TASKS-457: Audit findings: dead code and unused assets

Status: closed

## Description

- **Audited commit:** `55e1ca0953b0b2fa67491daac9321424a455da28`
- **Scope:** `src/`, `build.rs`, `tests/`, `bin/`, `.github/workflows/`, and `Cargo.toml`
- **Context reviewed:** ADR-0005, ADR-0008, ADR-0010, ADR-0011, ADR-0013 (and ADR-0015 for `src/cli/workflow/` module boundaries)
- **Overall verdict:** The codebase is remarkably clean across `build.rs`, `tests/common/mod.rs`, `tests/fixtures/mod.rs`, CLI flags/config keys, `bin/`, `.github/workflows/`, and `Cargo.toml`. Six concrete dead-code / unused-export findings exist in `src/` behind `pub` library boundaries where `rustc` and `cargo clippy` do not warn.

## Findings by Severity / Impact

### Medium Impact (`warning`)

1. **Dead write-only field `DetachedRuntime.log_path` and constant-`true` flag `DetachedRuntime.redirect_fd2`**
   - **Location:** `src/cli/workflow/detached.rs:125-144` and `src/cli/workflow/detached.rs:175-180`
   - **Rationale:** `DetachedRuntime.log_path: PathBuf` (line 128) is initialized to `PathBuf::new()` (line 178) and overwritten in `DetachedRuntime::switch_log` (line 140), but has zero readers anywhere in `src/` or `tests/`; callers read `det.ready.log_path` instead (`src/cli/workflow/launch.rs:593`). Likewise, `DetachedRuntime.redirect_fd2: bool` (line 129) is checked at line 136, but `DetachedRuntime` is constructed at only one site in the entire repository (`run_detached_command`, line 175-180) with `redirect_fd2: true` and is never set to `false` in production or tests. Both survive without compiler warnings because `DetachedRuntime` is `pub` and re-exported from `src/cli/workflow/mod.rs:15`.
   - **Recommended fix:** Remove `log_path` and `redirect_fd2` from `DetachedRuntime`, drop the redundant `self.log_path = path.to_path_buf()` assignment, and unconditionally call `sys::redirect_stderr_to(&file)` in `DetachedRuntime::switch_log`.

2. **Dead write-only field `RefTarget.name` (and redundant string clones)**
   - **Location:** `src/inspect.rs:104-108`, `src/inspect.rs:141-150`, and `src/inspect.rs:240-253`
   - **Rationale:** `RefTarget.name: String` (line 105) is allocated in `try_reference_exact` (`name.to_owned()`, lines 142 and 147) and cloned in `references_with_prefix` (`name.clone()`, lines 243 and 248, duplicating the `BTreeMap<String, RefTarget>` key), but has zero readers anywhere in `src/` or `tests/`. Every caller of `try_reference_exact`/`reference_exact` already holds the requested ref name, and every caller of `references_with_prefix` reads the map key. It avoids `dead_code` warnings solely because `RefTarget` is `pub` in `pub mod inspect`.
   - **Recommended fix:** Remove `pub name: String` from `RefTarget` and drop the redundant `name.to_owned()` / `name.clone()` allocations in `try_reference_exact` and `references_with_prefix`.

3. **Write-only production field `RunResult.raw_os_error` with dead plumbing in `hooks.rs`**
   - **Location:** `src/process.rs:234-240`, `src/process.rs:258,269,298,332,340`, `src/process.rs:1016`, and `src/cli/workflow/hooks.rs:71,90,154,164,174`
   - **Rationale:** `RunResult.raw_os_error: Option<i32>` (`src/process.rs:239`) has zero production readers and zero integration-test readers. Previously used when hook execution ran through `run_captured`, it became write-only once `run_hook_if_present_streaming` moved to `spawn_hook_streaming` (which handles `ENOEXEC` directly at `src/cli/workflow/hooks.rs:134`). `hooks.rs` still propagates `raw` from `child.wait()` (line 90) into synthetic `RunResult` literals (lines 154, 164, 174) passed exclusively to `format_failure` (`src/process.rs:914-937`), which ignores `result.raw_os_error`. The sole reader in the entire repository is the inline unit test `src/process.rs:1016` (`assert_eq!(res.raw_os_error, Some(libc::ENOEXEC))`).
   - **Recommended fix:** Remove `raw_os_error` from `RunResult` and the dead `raw` plumbing in `src/cli/workflow/hooks.rs:90,154,164,174` (only `cmd.spawn()` at line 71 needs `ENOEXEC` detection). Update the unit test at `src/process.rs:1016` to assert the `ENOEXEC` error via `res.err` (for example comparing against `io::Error::from_raw_os_error(libc::ENOEXEC).to_string()`), or verify `ENOEXEC` through a `#[cfg(test)]`-only helper instead of a public unread struct field.

4. **Production-dead `pub fn ActivityTracker::poll` kept alive only by inline unit tests**
   - **Location:** `src/tail.rs:132-141`
   - **Rationale:** `ActivityTracker::poll(&mut self, now_unix: i64)` converts an `i64` Unix timestamp into `SystemTime` and delegates to `self.poll_at(now)`. It has zero production callers anywhere in `src/` (both production callers, `src/cli/workflow/watch.rs:115,123` and `src/cli/workflow/sessions.rs:484`, call `poll_at` directly) and zero callers in `tests/`. Its only callers are inline unit tests inside `src/tail.rs` (`#[cfg(test)] mod tests`, lines 1755-2457).
   - **Recommended fix:** Change `pub fn poll` to `#[cfg(test)] fn poll` so the test-convenience wrapper stays out of the production binary and public library API while keeping the existing unit tests concise.

### Low Impact (`info`)

5. **22 unused `pub use` re-exports in `src/cli/workflow/mod.rs` (internal submodule helpers and constants)**
   - **Location:** `src/cli/workflow/mod.rs:14-53` (definitions in `src/cli/workflow/{detached,sessions,watch,worktrees}.rs`)
   - **Rationale:** Following the split of former `src/cli/workflow.rs` into domain submodules, `src/cli/workflow/mod.rs` re-exports 22 internal functions, constants, and helper structs that have zero callers outside `src/cli/workflow/` (neither `src/cli/mod.rs`, nor other `src/` modules, nor `tests/`) and do not appear in any external `pub` function signature:
     - `detached.rs`: `print_detached_launch`
     - `sessions.rs`: `pi_sessions_dir`, `task_lock_busy_error`
     - `watch.rs`: `SessionActivityCache`, `WATCH_COMPACT_THRESHOLD`, `WATCH_FAST_STEP`, `WATCH_FAST_THRESHOLD`, `WATCH_SLOW_STEP`, `format_activity_duration`, `format_elapsed_duration`, `format_watch_frame`, `next_activity_step`, `next_elapsed_step`, `next_watch_wait`, `render_watch_lines`, `watch_snapshot_idle`, `watch_state_interval`
     - `worktrees.rs`: `ensure_worktree_parent`, `find_selected_checkout`, `is_task_branch_for_id`, `task_worktree_name`, and `task_branch_name` (used only by sibling `launch.rs`)
     - Keeping these re-exported under `pub mod workflow` suppresses `rustc` `dead_code` diagnostics if any of them later becomes unused. (Types appearing in `pub fn` signatures—`DetachedLaunch`, `DetachedRuntime`, `ParallelWorkerCmdBuilder`, `DescribedTaskActivity`, `StatusReport`, `StatusReportResult`, `TaskCheckout`—and all integration-tested helpers are intentionally excluded.)
   - **Recommended fix:** Remove the 22 unused re-exports from `src/cli/workflow/mod.rs`, narrow `task_branch_name` to `pub(super)`, and narrow the remaining 21 single-file items to private (`fn`/`const`/`struct`).

6. **Unit-test-only field `TaskUpdate.commit` and redundant `pub mod history` in `src/store/`**
   - **Location:** `src/store/history.rs:16-19` and `src/store/mod.rs:6,18`
   - **Rationale:** `TaskUpdate.commit: gix::ObjectId` (`src/store/history.rs:17`) is populated in `TaskHistory::last_update` / `last_updates` (lines 181, 249, 343) but never read in production (`src/cli/mod.rs:676` and `src/store/archive.rs:163` read only `.unix_secs`) or in `tests/`; it is read only in inline unit tests (`src/store/history.rs:899-1175`). In addition, `src/store/mod.rs:6` declares `pub mod history;` alongside `pub use history::*;` (line 18) with zero `store::history::` path references anywhere. Flagged as `info` because `TaskUpdate.commit` strengthens unit-test assertions on exact commit attribution when commits share a 1-second timestamp; removing it would weaken those tests unless kept `#[cfg(test)]` or explicitly retained as a diagnostic field.
   - **Recommended fix:** Narrow `pub mod history;` in `src/store/mod.rs:6` to `mod history;` (keeping `pub use history::*;`), and either document `TaskUpdate.commit` as an intentional commit-attribution field or restrict it to `#[cfg(test)]` if only `.unix_secs` is desired in production.

## Audited Areas Confirmed Clean (No Action Needed)

- **Intentional ADR-0011 library/test seams in `src/` (excluded as non-findings):** `OpenHooks`, `DiscoveryEnv`, `SignatureEnv`, `CliContext`, `TaskStore::init`, `TaskStore::commit_changes`, `apply_cleanup`, `merge_task`, `launch_parallel_runs`, `build_status_report`, `watch_status_with_clock`, `watch_status_loop`, `WatchStateCollector::new`, `default_task_worktree_dir`, and `find_task_worktree` are all actively invoked by `tests/integration/*.rs` and/or `tests/fixtures/mod.rs`.
- **`build.rs` and `src/build_version.rs`:** Every `pub` item is invoked by `build.rs` or `tests/integration/build_version.rs`; `derive_build_version_isolated` is already gated with `#[cfg(test)]`.
- **`tests/common/mod.rs` and `tests/fixtures/mod.rs`:** `tests/common/mod.rs:1` is the sole `#![allow(dead_code)]` suppression in the repository. Every item in `tests/common/mod.rs` is actively used by either `src/lib.rs` unit tests or `tests/integration.rs` integration tests; the suppression is necessary solely because the module is included into both test crates and each uses a distinct subset. Every helper in `tests/fixtures/mod.rs` is actively used (with zero `allow(dead_code)` attributes).
- **CLI flags, subcommands, and config keys:** All 27 `CommandSpec` entries, 9 boolean flags, 10 value options, and short aliases in `src/cli/args.rs` match `.flag(...)`/`.value(...)` reads and dispatch arms in `src/cli/mod.rs`. All config keys in `src/config.rs` (`models.aliases`, `terminal.status`) and `src/store/task.rs` (`prefix`, `default_target_branch`, `task_branch_prefix`) are actively used.
- **`bin/` scripts and `.github/workflows/`:** All 16 scripts in `bin/` are invoked by `.github/workflows/ci.yml`, `.github/workflows/release.yml`, `bin/test-release`, or documented developer workflows (`bin/ci`, `bin/format`, `bin/install`, `bin/cloc`), with zero Go/libgit2 leftovers. `.github/workflows/actions.lock` matches every `uses:` entry in `ci.yml` and `release.yml`.
- **`Cargo.toml` dependencies and features:** All direct dependencies (`gix`, `libc`, `serde` with `derive`, `serde_json`, and dev-dependency `tempfile`) are actively used. All 9 `gix` features (`sha1`, `sha256`, `basic`, `merge`, `excludes`, `attributes`, `status`, `encoding-legacy`, `encoding-asian`) match ADR-0013 (`excludes` and `attributes` are already transitively implied by `merge` and `status` in `gix` 0.91.0, so they add zero crates while documenting direct usage).

## Closed (2026-12-11T16:54:13Z)

Split approved findings into focused implementation tasks:

- `TASKS-465`: Bound tail header and info/exclude reads, drop unreachable TooLarge arms, and narrow test-only/redundant store exports (Finding 4 `ActivityTracker::poll` and Finding 6 `pub mod history`, grouped with `TASKS-454` Finding 5)
- `TASKS-470`: Remove dead RunResult.raw_os_error and unused plumbing in hooks.rs (Finding 3)
- `TASKS-471`: Remove unused RefTarget.name field and redundant clones in src/inspect.rs (Finding 2)
- `TASKS-472`: Remove dead DetachedRuntime fields, trim unused workflow re-exports, and validate Topic in ensure_task_worktree (Findings 1 and 5, grouped with `TASKS-455` Finding 7)

Rejected/deferred:

- Finding 6 (`TaskUpdate.commit` field in `src/store/history.rs:17`): Deferred because `commit` strengthens inline unit-test assertions on exact commit attribution across equal 1-second timestamps, and conditionally compiling a struct field with `#[cfg(test)]` adds clutter for negligible gain.
