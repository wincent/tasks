# TASKS-456: Audit findings: test suite quality

Status: closed

## Description

- **Audited HEAD commit**: `55e1ca0953b0b2fa67491daac9321424a455da28`
- **Governing ADRs**: `docs/adrs/0011-test-suite-architecture-and-isolation.md`, `docs/adrs/0014-unsafe-rust-posture.md`, `docs/adrs/0005-minimize-dependency-footprint.md`
- **Verification baseline**: `cargo test --no-fail-fast` passed (176 lib unit tests in 6.60s; 323 passed / 1 ignored in `tests/integration.rs` in 56.16s; 1 passed in `tests/state_bare_relative_paths.rs` in 0.02s; 0 doc-tests) and `bin/vet` (`cargo clippy --all-targets -- -D warnings`) passed with zero warnings.

## Verified Compliance Baseline

- **ADR-0014 `unsafe` boundaries**: `#![deny(unsafe_code)]` is enforced at `src/lib.rs:1`, `src/main.rs:1`, `tests/integration.rs:1`, `tests/fixtures/mod.rs:1`, and `tests/state_bare_relative_paths.rs:1`. All test `unsafe` FFI helpers are confined to `tests/common/mod.rs`, every `unsafe` block is documented (`bin/vet` clean), and all 23 `pub` items in `tests/common/mod.rs` are actively referenced.
- **ADR-0011 process-global mutation**: Zero calls to `std::env::set_var` or `std::env::remove_var` exist in `src/` or `tests/`. Process CWD mutation (`std::env::set_current_dir`) is isolated in the dedicated single-test binary `tests/state_bare_relative_paths.rs`.
- **Naming & SSH prerequisites**: Integration test module names under `tests/integration/` are domain-scoped with no leftover port-era suffixes. `ssh-keygen` helpers in `tests/fixtures/mod.rs:600-649` fail loudly via `.expect(...)` rather than silently skipping.

## High-Impact Findings

### 1. Hand-rolled PTY runners, unreachable timeout guard, and missing RAII child cleanup

- **Locations**:
  - `tests/integration/status.rs:736-789` (`run_pty_watch` in `status_watch_validation_and_real_pty_sigint_clean_exit`)
  - `tests/integration/parallel.rs:739-805` (`parallel_real_pty_watch_and_sigint_clean_termination`) and `tests/integration/parallel.rs:898-925` (`parallel_real_pty_dumb_term_and_sigterm_handling`)
  - `tests/fixtures/mod.rs:248-280` (`SplitPtyChild`), `tests/fixtures/mod.rs:457-498` (`run_tasks_pty_prompt`), `tests/fixtures/mod.rs:502-548` (`run_tasks_pty_until`)
  - `src/state.rs:807-843` (`state_lock_lend_cloexec_persists_in_child_process_after_parent_drop`)
- **Rationale**:
  - `fixtures::run_tasks_pty_until` (`tests/fixtures/mod.rs:527-530`) breaks out of its read loop and drops `master` immediately after sending `SIGINT`, discarding post-signal teardown output (`WATCH_LEAVE`, OSC 7501 `clear`) and dropping `ExitStatus`. As a result, `status.rs:736-789` and `parallel.rs:739-782` hand-roll raw `open_pty_pair` + `slave.try_clone()` + reader threads inline.
  - In `status.rs:753-776`, `master` is never put in non-blocking mode, so if the child stalls before producing output, `master.read(&mut buf)` blocks indefinitely and the `if Instant::now() > deadline` `SIGKILL` guard at `status.rs:771` is unreachable.
  - In `parallel.rs:761`, `Ok(0) | Err(_) => break` aborts PTY draining on transient `EINTR` rather than retrying.
  - `SplitPtyChild` (`tests/fixtures/mod.rs:251-278`, used in `tests/integration/launch_lifecycle.rs:177,238` and `tests/integration/show_glow.rs:217`) has no `Drop` implementation, and `status.rs:749`, `parallel.rs:743`, and `parallel.rs:898` do not wrap their spawned `tasks` `Child` in `ChildGuard`. Any panic in `read_pid_file`, `recv_timeout`, or an assertion leaks an unreaped child (which forced `show_glow.rs:216-218` to add a manual `PidGuard`). Likewise, `run_tasks_pty_prompt` (`tests/fixtures/mod.rs:457-498`) has no read timeout.
  - In `src/state.rs:807-843`, the `/bin/sh` child loops on `while [ ! -f "$2" ]; do sleep 0.02; done` without `crate::test_common::PidGuard`, so a panic before writing `gate` orphans an infinite-loop shell; lines `821-826` also hand-roll a 200x10ms sleep loop instead of calling `crate::test_common::wait_until`.
- **Recommended fix**:
  - Add RAII `Drop` cleanup (terminating and reaping `child` and joining reader threads) to `SplitPtyChild` in `tests/fixtures/mod.rs`, and add a bounded non-blocking timeout to `run_tasks_pty_prompt`.
  - Add a shared interactive PTY helper in `tests/fixtures/mod.rs` (preserving `#![deny(unsafe_code)]`, using `common::set_nonblocking` / `ChildGuard`) that waits for a sentinel under a real non-blocking deadline, signals the child (or runs a caller hook), and continues draining `master` to EOF/`EIO` (retrying `EINTR`) before returning `(ExitStatus, stdout, stderr)`. Migrate `status.rs:736-789` and `parallel.rs:739-805` to it, wrap `parallel.rs:898` `term_child` in `ChildGuard`, and guard `src/state.rs:807` with `PidGuard` + `wait_until`.

### 2. Host-dependent hardcoded `PATH` values in integration tests (ADR-0011)

- **Locations**:
  - `tests/integration/presentation.rs:764` (`("PATH", "/usr/bin:/bin")`) and `tests/integration/presentation.rs:781` (`format!("{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin", bin_dir.display())`)
  - `tests/integration/tail.rs:52` (`format!("{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin", bin_dir.display())`)
  - `tests/integration/show_glow.rs:49,105,129,177,208,298` and `tests/integration/checkout_worktree_sh.rs:83,642` (`format!("{}:/usr/bin:/bin", ...)`)
- **Rationale**:
  - `presentation.rs:764` tests missing-`pi` preflight by passing host `PATH=/usr/bin:/bin`, which fails spuriously if `pi` is installed in `/usr/bin` (unlike `parallel.rs:463` and `show_glow.rs:74`, which use an empty `TempDir`).
  - `presentation.rs:781` and `tail.rs:52` hardcode macOS Homebrew directories (`/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin`) instead of prepending `bin_dir` to `std::env::var("PATH")` like `TestEnv::path_env()` (`tests/fixtures/mod.rs:1239`), breaking on environments where `git` or POSIX tools live outside those directories (such as NixOS or custom prefixes). `show_glow.rs` and `checkout_worktree_sh.rs` repeat the same hardcoded `/usr/bin:/bin` pattern 8 times.
- **Recommended fix**:
  - Use an empty `TempDir` for `PATH` in `presentation.rs:764`, add a small `pub fn prepend_path(dir: &Path) -> String` helper in `tests/fixtures/mod.rs` (reused by `TestEnv::path_env`), and migrate `presentation.rs:781`, `tail.rs:52`, `show_glow.rs`, and `checkout_worktree_sh.rs` onto it.

### 3. Oversized multi-topic mega-tests inflating critical-path wall time and hurting failure localization

- **Locations & measured timings** (16-core host; solo = single-test wall time, load = 4-worker run):
  - `tests/integration/merge.rs:2831-3163` (`publish_merge_phase2_coordinates_with_metadata_lock_and_external_store_ref_lock`, 333 lines, **5.64s solo / 10.15s load**): serially builds 3 independent repos and spawns 3 full `tasks merge 1` subprocesses plus 5 nested `tasks` hook subprocesses in one `#[test]`.
  - `tests/integration/merge.rs:2543-2761` (`auto_removal_fails_closed_on_ticket_read_errors_and_pinned_refs`, 219 lines, **4.28s solo / 10.55s load**): serially creates 9 independent repos and runs 9 full merges (6 ticket/ref mutations + 3 `locked_ref` cases) on a single test thread.
  - `tests/integration/pi_launcher_workflows.rs:1421-1572` (`tasks_run_background_and_go_background_honor_and_scrub_pi_coding_agent_dir`, 152 lines, **2.34s solo / 9.00s load**): runs 4 sequential detached background lifecycles in one `#[test]`.
  - `tests/integration/store_mutations.rs:1872-2041` (`store_symlinks_large_file_preopen_collision_and_tty_sanitization`, 170 lines, **4.10s load**): bundles symlink rejection, a 17 MiB file write/commit, pre-open batch collision checks, and 2 repos with 3 PTY runs in one `#[test]`.
  - `tests/integration/sparse_merge.rs:1867-1989` (`criss_cross_merge_refuses_multiple_merge_bases_in_both_lca_orderings`, 123 lines + 74-line helper, **1.59s solo / 7.05s load**) and `tests/integration/cleanup.rs:1569-1773` (`cleanup_refuses_criss_cross_unmerged_branches_in_both_lca_orderings`, 205 lines, **1.80s solo / 7.01s load**): build multiple criss-cross DAGs via ~17 `git` subprocess spawns per repo instead of in-process `gix` plumbing (`commit_tree_plumbing` / `edit_tree`, per ADR-0011).
  - Additional 150-242 line multi-topic tests bundling 4-7 unrelated sub-cases in one `#[test]`: `tests/integration/discovery.rs:1319-1560` (242 lines), `tests/integration/worktrees.rs:2215-2447` (233 lines), `tests/integration/worktrees.rs:2449-2672` (224 lines), `tests/integration/merge.rs:2119-2341` (223 lines), `tests/integration/worktrees.rs:1756-1961` (206 lines), `tests/integration/command_editor.rs:266-460` (195 lines), `tests/integration/cleanup.rs:782-973` (192 lines), `tests/integration/merge.rs:1387-1576` (190 lines), `tests/integration/sparse_merge.rs:582-768` (187 lines), `tests/integration/status.rs:141-326` (186 lines), `tests/integration/status.rs:649-818` (170 lines, mixing fast in-process flag validation with real-PTY subprocess spawning), `tests/integration/signing.rs:14-194` (181 lines), and `tests/integration/tail.rs:106-256` (151 lines, 5 distinct scenarios; `tail.rs` has only 2 `#[test]` functions total).
- **Rationale**: Bundling independent multi-repo or multi-subprocess scenarios into single `#[test]` functions serializes work that `cargo test` would otherwise execute in parallel across cores (contributing directly to the 56.16s integration wall time) and obscures which behavior regressed on failure.
- **Recommended fix**: Split the slowest multi-repo mega-tests (`merge.rs:2831`, `merge.rs:2543`, `pi_launcher_workflows.rs:1421`, `store_mutations.rs:1872`, `sparse_merge.rs:1867`, `cleanup.rs:1569`, `status.rs:649`, `tail.rs:106`) into focused per-scenario `#[test]` functions sharing file-local helpers, and construct pure-plumbing graph fixtures (starting with the criss-cross DAG builders) in-process via `gix` per ADR-0011 rather than spawning ~17 `git` commands per repo.

### 4. Incomplete Git environment scrubbing in `src/build_version.rs` isolated test helper (ADR-0011)

- **Location**: `src/build_version.rs:289-325` (`run_git`, exercised by `derive_build_version_isolated` across `tests/integration/build_version.rs`) and `tests/integration/build_version.rs:12` (local `fn run_git` shadowing `fixtures::run_git`).
- **Rationale**: When `isolated_home` is `Some(home)`, `src/build_version.rs:296-320` scrubs `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_COMMON_DIR`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`, and `GIT_CONFIG_SYSTEM`, but omits `GIT_CONFIG`, `GIT_ATTR_NOSYSTEM=1`, `GIT_TEMPLATE_DIR`, `GIT_NAMESPACE`, `GIT_GRAFT_FILE`, `GIT_REPLACE_REF_BASE`, and `GIT_NO_REPLACE_OBJECTS` that `tests/fixtures/mod.rs:24-69` and `src/lib.rs:24-70` scrub. A host `GIT_CONFIG`, `GIT_NAMESPACE`, or `GIT_REPLACE_REF_BASE` can leak into `build_version` tests.
- **Recommended fix**: Align `src/build_version.rs:306-320` with the full `GIT_*` scrubbing list in `tests/fixtures/mod.rs` / `src/lib.rs`, and rename `tests/integration/build_version.rs:12` `run_git` to `run_git_fixed_date` so it does not shadow `fixtures::run_git`.

## Medium-Impact Findings

### 5. Duplicated fixture boilerplate across integration test modules

- **Locations**:
  - **Bare repo + worktrees layout (4 copies)**: `tests/integration/store_mutations.rs:1172-1244` (`BareRepoWorktreesLayout`), `tests/integration/pi_launcher_workflows.rs:1132-1255` (`BareContainerFixture`), `tests/integration/checkout_worktree_sh.rs:109-165` (inline), and `tests/integration/merge.rs:1818-1860` (inline). Notably, the first three create a throwaway `seed` repo and run `git push` (~8 `git` spawns), whereas `merge.rs:1826` uses `git worktree add --orphan -b main` directly (~3 `git` spawns).
  - **Criss-cross history builder (verbatim ~70-line duplicate)**: `tests/integration/sparse_merge.rs:1787-1860` (`build_criss_cross_history`) and `tests/integration/cleanup.rs:1572-1643` (`build_criss_cross`).
  - **Trigger-on-substring `Write` wrappers (3 copies)**: `tests/integration/cleanup.rs:1776-1810` (`MutatingAfterFirstLineWriter`), `tests/integration/merge.rs:2440-2470` (`PreAutoRemoveWriter`), and `tests/integration/merge.rs:2695-2723` (`LockingWriter`).
  - **Repo-init drift**: `TestEnv::new` (`tests/fixtures/mod.rs:1194-1228`) duplicates `init_tasks_repo` (`tests/fixtures/mod.rs:1165`) and omits writing `[user]` into `.git/config`, and `init_parallel_repo` (`tests/integration/parallel.rs:30-36`) duplicates `TestEnv::new`'s `.git/info/exclude` setup.
- **Recommended fix**: Move `BareRepoWorktreesLayout` (using the faster `--orphan` pattern), an in-process `gix` `build_criss_cross_history`, and a generic `TriggerWriter<F>` into `tests/fixtures/mod.rs` (keeping `#![deny(unsafe_code)]`), and have `TestEnv::new` delegate to `init_tasks_repo`.

### 6. Misplaced tests and overly broad integration modules

- **Locations**:
  - `tests/integration/inspect.rs:1094-1119` (`permissions_guard_restores_nested_locked_dirs_on_panic`) tests `fixtures::PermissionsGuard` and belongs in `tests/fixtures/mod.rs`'s existing `#[cfg(test)] mod tests` alongside `child_guard_terminates_and_reaps_on_drop_and_escalates_to_sigkill`.
  - `tests/integration/inspect.rs:513-647` (`tree_changes_history_paths_records_and_topic_blobs`) tests `tasks::history` rather than `tasks::inspect`, and `tests/integration/inspect.rs:649-753` (`validate_index_format_bytes_and_edit_tree`) tests `tasks::transactions` (`validate_index_format_bytes` and `edit_tree`).
  - `tests/integration/worktrees.rs` (2,966 lines, 29 tests): lines `177-323` test `tasks::sparse_merge` (`sparse_checkout_trees` / `merge_clean_into_index`, overlapping `tests/integration/sparse_merge.rs:20`), and lines `1316-1754` (`custom_task_branch_prefix_*`, 6 cross-cutting tests spanning worktrees, topics, merge, and cleanup) form a cohesive standalone domain module.
  - `tests/integration/merge.rs` (3,321 lines, 36 tests) is the largest test file in the repository and bundles 4 distinct domains: auto-removal guards, merge hooks, signing/sync, and Phase 2 lock/CAS concurrency.
  - `tests/integration/cli.rs` (1,490 lines, 15 tests) mixes pure repo-free argument/help validation (`help_trailing_option_validation...`, `parse_time_validation...`, `help_usage_exit_codes...`) with `archive --query`, `list --verbose`, `show`/`check` diagnostics, and `--body-file` FIFO tests (split between `cli.rs:535` and `command_editor.rs:27`). Additionally, `cli.rs:1283` (`help_usage_exit_codes_and_mutating_typo_refusal`) initializes a full Git repo via `init_tasks_repo_with` + `tasks init` even though lines `1296-1392` test pure help/usage formatting that needs no repo.
  - `tests/integration/build_version.rs:43-71` (`resolve_version_precedence`) tests `tasks::cli::resolve_version` (pure unit logic in `src/cli/mod.rs`) inside an integration test file.
- **Recommended fix**: Relocate `permissions_guard_restores_nested_locked_dirs_on_panic` to `tests/fixtures/mod.rs`, move `history` / `transactions` tests out of `inspect.rs` and `sparse_checkout_*` tests out of `worktrees.rs` into `sparse_merge.rs`, split `merge.rs` into 2-3 cohesive domain modules (e.g., `merge_hooks.rs`, `merge_auto_removal.rs`, `merge.rs`), extract `custom_branch_prefix.rs` from `worktrees.rs`, move `resolve_version_precedence` and repo-free help/usage assertions into `src/cli/` unit tests (or run `cli.rs:1283` without `init_tasks_repo_with`), and consolidate `--body-file` tests together.

### 7. Wall-clock sleeps used for lock-contention coordination (ADR-0011)

- **Locations**:
  - `tests/integration/merge.rs:3075` (`std::thread::sleep(Duration::from_millis(50))` in `publish_merge_phase2_coordinates_with_metadata_lock_and_external_store_ref_lock`)
  - `tests/integration/cleanup.rs:2086` (`50ms`) and `tests/integration/cleanup.rs:2136` (`100ms`) in `cleanup_apply_waits_for_transient_metadata_lock`
- **Rationale**: In `merge.rs:3075`, after observing `merge.lock` and `metadata_lock`, the test sleeps 50ms with no post-sleep liveness assertion before dropping `ext_lock`, relying on wall-clock timing to hope Phase 2 hit `RefTxError::Locked` at least once. In `cleanup.rs:2086,2136`, the sleep serves as a brief hold window before asserting `probe_lock_held`, adding 150ms unconditionally without checking `child.try_wait()`.
- **Recommended fix**: Add a `try_wait` accessor to `ChildGuard` and assert the child is still running before dropping the lock; for `merge.rs:3075`, consider an injectable retry counter or in-process unit test of the Phase 2 `RefTxError::Locked` retry loop so the retry itself is proven deterministically without a blind sleep.

### 8. Inconsistent prerequisite handling and silent skips

- **Locations**:
  - **Root permission skips**: `tests/integration/inspect.rs:31-32,162-163,271-272,407-408,1096-1097` silently `if is_root() { return; }` at function entry, while `inspect.rs:1082`, `signing.rs:173`, `store_mutations.rs:77`, `src/cli/workflow/hooks.rs:261`, `src/cli/workflow/parallel.rs:1079`, `src/safe_fs.rs:1535`, and `src/state.rs:987` silently skip only the `chmod 0o000` sub-block via `if !is_root()`.
  - **Reftable live-init skip**: `tests/integration/sha256_and_reftable.rs:596-604` silently `continue`s if `git init --ref-format=reftable` is unsupported, and part 2 (`sha256_and_reftable.rs:635-652`) tests synthesized format v2 and unknown extensions but does **not** include an unconditional synthesized `[extensions] refStorage = reftable` case.
  - **Duplicated case-insensitive FS probe**: `tests/integration/store_mutations.rs:21-28` (`is_case_insensitive_fs`) vs `tests/integration/worktrees.rs:2334` (ad-hoc `opened.common_dir.join("refs/heads/Main").exists()`), both silently bypassing 7 case-collision sub-cases on case-sensitive Linux filesystems.
- **Recommended fix**:
  - Centralize `is_case_insensitive_fs(dir: &Path)` in `tests/fixtures/mod.rs` and remove both ad-hoc copies.
  - Add an unconditional synthesized `[extensions] refStorage = reftable` case to `sha256_and_reftable.rs:635-652` so reftable fail-closed rejection is always tested even on Git < 2.45, and emit an explicit `eprintln!` notice when live reftable init or root-incompatible permission checks are skipped.

## Low-Impact Findings

### 9. Verified duplicate integration test

- **Location**: `tests/integration/launch_lifecycle.rs:281-290` (`tasks_run_propagates_nonzero_exit_code`) vs `tests/integration/pi_launcher_workflows.rs:181-189` (`tasks_run_blocks_on_nonzero_exit_and_records_status_reason`).
- **Rationale**: Both create a full `TestEnv`, install a mock `pi` with `#!/bin/sh\nexit <N>\n`, run `tasks run 1`, and assert exit code `<N>` and `blocked` status. `pi_launcher_workflows.rs:181-189` strictly subsumes `launch_lifecycle.rs:281-290` by also asserting stderr wording and `tasks status --json` output.
- **Recommended fix**: Delete `tests/integration/launch_lifecycle.rs:281-290` to eliminate redundant `TestEnv` + subprocess work with zero coverage loss.

## Closed (2026-12-11T16:54:12Z)

Split approved findings into focused implementation tasks:

- `TASKS-475`: Harden PTY test helpers, add RAII child cleanup in PTY and state.rs tests, and drop duplicate exit-code test (Findings 1, 7 `ChildGuard::try_wait`, and 9)
- `TASKS-476`: Align build_version.rs Git env scrubbing and move resolve_version_precedence to cli unit tests (Findings 4 and 6 partial)
- `TASKS-477`: Add unconditional synthesized reftable rejection test and explicit skip notices in sha256_and_reftable.rs (Finding 8 partial)
- `TASKS-478`: Add shared test fixtures and replace hardcoded PATH values across integration tests (Findings 2, 5 foundation, 6 `PermissionsGuard`, and 8 `is_case_insensitive_fs`)
- `TASKS-479`: Decompose tests/integration/merge.rs, split slow mega-tests, and harden Phase 2 lock-retry checks (Findings 3, 5, 6, and 7 for `merge.rs`)
- `TASKS-480`: Split criss-cross mega-tests in cleanup.rs and sparse_merge.rs, adopt shared fixtures, and harden lock-wait checks (Findings 3, 5, and 7 for `cleanup.rs` and `sparse_merge.rs`)
- `TASKS-481`: Split remaining slow mega-tests and migrate bare-layout, parallel-repo, and case-sensitivity boilerplate (Findings 3, 5, and 8 for `pi_launcher_workflows.rs`, `store_mutations.rs`, `status.rs`, `tail.rs`, and `parallel.rs`)
- `TASKS-482`: Extract custom_branch_prefix and history/transactions test modules, relocate sparse_checkout tests, and tidy cli/inspect skips (Findings 6 and 8 for `worktrees.rs`, `inspect.rs`, and `cli.rs`)

Rejected/deferred:

- Finding 3 (moderate ~150-240 line cohesive test functions in `discovery.rs`, `worktrees.rs`, `command_editor.rs`, and `signing.rs`): Deferred to avoid low-ROI churn; focused splitting targets the 8 slowest multi-repo/multi-lifecycle mega-tests that dominate critical-path wall time.
- Finding 6 (consolidating `--body-file` FIFO tests between `cli.rs` and `command_editor.rs`): Deferred as minor low-impact churn.
