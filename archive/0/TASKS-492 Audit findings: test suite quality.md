# TASKS-492: Audit findings: test suite quality

Status: closed

## Description

- **Audited commit**: `a24f3875050a469e990deae3eb9207b385c4f8e5`
- **Standing invariants**: `docs/adrs/0011-test-suite-architecture-and-isolation.md`, `docs/adrs/0014-unsafe-rust-posture.md`, `docs/adrs/0005-minimize-dependency-footprint.md`
- **Measured baseline (16-CPU host)**: `--lib` 195 passed in 6.03-7.34s (4.81s in a single test); `--test integration` 368 passed, 1 ignored in 51.74-54.96s; `--test state_bare_relative_paths` 1 passed in 0.03s; `--doc` 0 tests. `#![deny(unsafe_code)]`, zero `set_var`/`remove_var` calls, and `set_current_dir` isolation in `tests/state_bare_relative_paths.rs` are intact.
- **Overall posture**: Safety/isolation boundaries are mostly solid; found 1 high-severity flaky sleep coordination violation of ADR-0011, 5 medium/warning speed/organization/isolation findings, and 3 lower-impact hygiene items.

---

## Actionable Findings

### High (Error)

#### 1. Wall-clock `sleep(100ms)` coordination in `cleanup_apply_re_verifies_candidate_ticket_cleanliness_under_lock` (ADR-0011 violation)
- **Location**: `tests/integration/cleanup.rs:2243,2376` (also related sleep-based lock-hold checks at `tests/integration/cleanup.rs:1993,2050` and `tests/integration/merge_auto_removal.rs:601`)
- **Rationale**: `cleanup_apply_re_verifies_candidate_ticket_cleanliness_under_lock` (334 lines) uses wall-clock `std::thread::sleep(Duration::from_millis(100))` at lines 2243 and 2376 to wait for `select_destination` to finish in a child `tasks cleanup --apply` process before dirtying the ticket file. Under CPU load, if `select_destination` takes >100ms, the test dirties the file before `select_destination` and still passes without exercising post-`select_destination` under-lock re-verification. Meanwhile, `src/cli/workflow/cleanup.rs:1129` (`clean_apply_re_verifies_ticket_cleanliness_and_target_after_select_destination`) already deterministically verifies the exact post-`select_destination` branch/worktree/untracked TOCTOU invariants in-process without sleeps.
- **Recommended fix**: Split `cleanup_apply_re_verifies_candidate_ticket_cleanliness_under_lock` into focused tests, keep the deterministic `merge.lock`-synchronized worktree TOCTOU checks (cases 1 and 3), and replace the racy 100ms-sleep branch-cleanup TOCTOU checks with either a deterministic synchronization hook or rely on the existing deterministic unit test in `src/cli/workflow/cleanup.rs:1129` plus a single non-racy CLI smoke check.

---

### Medium (Warning)

#### 2. Single unit test dominates `cargo test --lib` (4.81s of 6.0-7.3s total)
- **Location**: `src/store/commit.rs:1494` (`store::commit::tests::bulk_archive_plan_and_move_round_trip_across_multiple_buckets`)
- **Rationale**: This single test accounts for 65-75% of the entire unit test suite wall time (the other 194 unit tests finish by t=3.49s). It seeds 250 tasks (`1..=150`, `1001..=1050`, `2001..=2050`), archives all 250, and unarchives all 250, triggering ~750 durable `write_worktree_file_durable` (`sync_all`/APFS `F_FULLFSYNC`) writes. Inspection of `src/store/archive.rs`, `src/store/commit.rs`, and `src/store/scan.rs` (`BatchTicketReader`) confirms there is no batch-size or chunking threshold anywhere in these code paths.
- **Recommended fix**: Reduce the fixture to a small multi-entry set per bucket (e.g., `(1..=5).chain(1001..=1005).chain(2001..=2005)` — 15 tasks across 3 buckets) to preserve 100% of multi-bucket planning, directory creation, `BatchTicketReader`, `TreeLookupCache`, `DurableBatch`, and archive/unarchive coverage while cutting `cargo test --lib` wall time nearly in half.

#### 3. Oversized multi-topic mega-tests hurting integration parallelism and failure localization
- **Location**:
  - `tests/integration/pi_launcher_workflows.rs:1610` (`tasks_run_and_pi_reject_mid_run_topic_retarget_without_merge`, 4.31s, 3 sequential launches) and `:273` (`tasks_pi_interactive_commit_resume_no_commit_nonzero_and_no_osc7501`, 3.32s, 4 sequential PTY launches)
  - `tests/integration/merge_hooks.rs:651` (`concurrent_metadata_update_during_pre_merge_commit_fails_cas_without_overwriting`, 3.68s, 223L, 3 independent `TempDir` + `init_tasks_repo` + `tasks merge` blocks)
  - `tests/integration/merge.rs:106` (`preflight_assume_unchanged_merge_ff_off_bogus_reserved_topic_and_messages`, 2.90s, 3 separate `TempDir` blocks) and `:376` (`mid_run_topic_change_aborts_auto_merge_and_no_change_close_uses_run_result_heading`, 2.49s, 2 unrelated `TempDir` + mock-`pi` blocks)
  - `tests/integration/store_mutations.rs:1054` (`prospective_mutating_commands_bootstrap_tasks_checkout_so_piped_paths_exist`, 2.65s, 7 separate `TempDir` blocks)
  - `tests/integration/presentation.rs:344` (2.95s), `:650` (2.94s), and `:453` (2.57s, 3 sequential PTY launches)
  - `tests/integration/launch_lifecycle.rs:30` (112L) and `:501` (151L, 2.38s)
  - `tests/integration/command_editor.rs:267` (195L, 6 unrelated sub-cases, 1.24s)
  - `tests/integration/discovery.rs:308` (8 separate `init_git_repo` blocks) and `:1642` (219L, 11 sub-cases)
  - `tests/integration/sparse_merge.rs:1540` (169L, 1.19s)
- **Rationale**: `cargo test --test integration` takes 51.7-55.0s on 16 cores (top 11 modules sum to 239.5s of single-test time), driven heavily by mega-tests that run 3-7 independent full-repo or full-`tasks run`/`tasks pi` lifecycles sequentially in one `#[test]`, reducing per-test parallelism and obscuring failure localization.
- **Recommended fix**: Decompose these multi-topic mega-tests into cohesive, single-behavior `#[test]` functions (sharing small private setup helpers) so `cargo test` parallelizes independent scenarios across cores and failures localize to the exact broken behavior.

#### 4. Heavy subprocess coverage for pure logic and redundant subprocess matrix
- **Location**: `tests/integration/launch_lifecycle.rs:656`, `tests/integration/pi_launcher_workflows.rs:1309-1609`, and `tests/integration/merge.rs:1017`
- **Rationale**:
  1. `tests/integration/launch_lifecycle.rs:656` (`json_progress_truncation_1mib_line_cap_missing_toolname_and_needs_attention`, 2.81s) spawns 3 full `tasks run` subprocesses + worktrees + mock `pi` scripts to test pure parsing/formatting (`PiJsonProgress::push_bytes` 1 MiB line cap, missing `toolName`, ANSI-stripped `needs_attention`, and `short_result` 1200-rune truncation) because `src/cli/workflow/launch.rs` has zero `#[cfg(test)]` unit tests.
  2. `tests/integration/pi_launcher_workflows.rs:1309-1609` runs 6 separate full-subprocess integration tests for `PI_CODING_AGENT_DIR` (including `tasks_run_parallel_honors_and_scrubs_pi_coding_agent_dir` at 3.76s), where 5 of them run `git add` + `git commit` inside a fresh worktree (`install_pi_dir_capturing_mock_pi`) even though unit tests in `src/cli/workflow/detached.rs:860` and `src/cli/workflow/parallel.rs:1095` already exhaustively verify env forwarding/scrubbing and checking `PI_CODING_AGENT_DIR` + session path needs no git commit or merge.
  3. `tests/integration/merge.rs:1017` (`concurrent_merges_with_metadata_commits_create_and_cleanup_do_not_contend_or_deadlock`, 5.54s, #1 slowest integration test) runs up to 40 synchronous `TaskStore` status commits + 3 creates + 10 cleanup passes against 4 concurrent merges.
- **Recommended fix**: (1) Add direct unit tests in `src/cli/workflow/launch.rs` for `PiJsonProgress` and `short_result`, keeping one lean integration test for end-to-end wiring. (2) Drop unnecessary git commits/merges from the `PI_CODING_AGENT_DIR` mock `pi` and consolidate redundant `--background` variants (which all share `start_detached_worker_with_exe`). (3) Cap metadata churn in `merge.rs:1017` (e.g., `ops >= 12`, `runs >= 3`) to trim critical-path fsync contention while preserving concurrency/deadlock coverage.

#### 5. Catch-all / grab-bag integration test modules mixing unrelated domains
- **Location**: `tests/integration/history_and_transactions.rs`, `tests/integration/store_mutations.rs`, `tests/integration/launch_lifecycle.rs`, `tests/integration/pi_launcher_workflows.rs`, `tests/integration/merge.rs:376`, `tests/integration/cli.rs:536`
- **Rationale**:
  1. `tests/integration/history_and_transactions.rs` (253L, 2 tests) is a grab-bag mixing `tasks::history` (`tree_changes_history_paths_records_and_topic_blobs`) and `tasks::transactions` (`validate_index_format_bytes_and_edit_tree`), even though `tests/integration/transactions.rs` (937L) and `src/history.rs` unit tests already exist.
  2. `tests/integration/store_mutations.rs` (2,004L, 28 tests) bundles three distinct domains: core store mutations, 7 bare-repo/worktrees-layout tests (`L871-1053`, `L1163-1593`, ~615L, including `merge`, `cleanup`, and commit signing), and 7 `tasks store` artifact tests (`L825-870`, `L1700-2004`, ~350L).
  3. `tests/integration/launch_lifecycle.rs` (1,303L) and `tests/integration/pi_launcher_workflows.rs` (1,721L) split `run`/`go`/`pi` tests inconsistently, with `launch_lifecycle.rs:297` (`tasks_run_parallel_propagates_worker_exit_code`) belonging in `tests/integration/parallel.rs`, `launch_lifecycle.rs:750-1122` (372L) forming a self-contained `--ready-fd` detached-startup suite, and `tests/integration/merge.rs:376` testing `tasks run` launcher behavior alongside `pi_launcher_workflows.rs:1610`.
  4. `tests/integration/cli.rs:536` (`body_file_supports_fifo_and_process_substitution_and_rejects_dir_and_oversized`) overlaps directly with `tests/integration/command_editor.rs:28` (`empty_body_rejection_and_fifo_body_file_across_commands`) on FIFO and `bash <(...)` process-substitution `--body-file` coverage.
- **Recommended fix**: Move `validate_index_format_bytes_and_edit_tree` to `tests/integration/transactions.rs` (or `src/transactions.rs`), move the `history` test into `src/history.rs` unit tests, and delete `tests/integration/history_and_transactions.rs`; extract `tests/integration/bare_worktrees_layout.rs` (optionally co-locating the 4 `BareContainerFixture` tests from `pi_launcher_workflows.rs:1132-1308`) and `tests/integration/store_artifacts.rs`; move `launch_lifecycle.rs:297` to `parallel.rs`, move `merge.rs:376` to `pi_launcher_workflows.rs`, and separate detached `--ready-fd` startup tests cleanly; consolidate `--body-file` tests into `tests/integration/command_editor.rs`.

#### 6. Missing RAII `PermissionsGuard` in directory-locking unit tests (`TempDir` cleanup hazard)
- **Location**: `src/safe_fs.rs:1820-1833` (`ro_sub` `0o500`, `nox_sub` `0o000`), `src/inspect.rs:1538-1544` (`dir` `0o000`/`0o444`/`0o111`), `src/inspect.rs:1598-1620` (`trap_locked` `0o000`), `src/state.rs:980-982` (`ro_dir` `0o500`), and `tests/integration/discovery.rs:2188,2294` (regular file `unreadable` `0o000`)
- **Rationale**: Four unit tests lock directories to `0o000`/`0o500` with raw `fs::set_permissions` and restore permissions manually after `.unwrap()`/`.unwrap_err()`/`assert!` calls. If an assertion panics before the manual restore in directory-locking tests, `TempDir::drop` fails to remove the locked directory and leaks it in `$TMPDIR`, violating ADR-0011's isolation guarantee even though `PermissionsGuard` already exists in `tests/fixtures/mod.rs:1954`.
- **Recommended fix**: Move `PermissionsGuard` into `tests/common/mod.rs` (alongside existing safe guards `PidGuard` and `ProcessGroupGuard`, re-exported via `tests/fixtures/mod.rs` and `src/lib.rs::test_common`, keeping `#![deny(unsafe_code)]` intact everywhere else per ADR-0014) and use it in all five sites.

---

### Low (Info)

#### 7. Inconsistent `is_root()` skip diagnostics for permission-dependent tests
- **Location**: `tests/integration/inspect.rs:22`, `src/inspect.rs:1525,1562`, `tests/fixtures/mod.rs:2377`, `tests/integration/signing.rs:173`, `tests/integration/store_mutations.rs:68`, `src/cli/workflow/hooks.rs:278`, `src/cli/workflow/parallel.rs:1079`, `src/safe_fs.rs:1804`, `src/state.rs:977`
- **Rationale**: External tools (`git`, `ssh-keygen`, `bash`) consistently fail loudly, and `tests/integration/sha256_and_reftable.rs:626` logs an explicit skip diagnostic. However, `is_root()` checks are inconsistent: `tests/integration/inspect.rs:22` defines a local `skip_if_root` helper that logs via `eprintln!`, while `src/inspect.rs:1525,1562` and `tests/fixtures/mod.rs:2377` silently `return;`, and 6 other sites silently bypass `if !is_root()` blocks with no output.
- **Recommended fix**: Centralize `skip_if_root(check: &str) -> bool` in `tests/common/mod.rs` (re-exported via `tests/fixtures/mod.rs` and `crate::test_common`) so every permission-dependent test or sub-check reports a consistent skip diagnostic when executed as root.

#### 8. Residual duplicated fixture boilerplate and mock-`pi` setup
- **Location**: `tests/integration/pi_launcher_workflows.rs:30,501,711,1152,1353,1627`, `tests/integration/presentation.rs:474`, `tests/integration/tail.rs:42`, `tests/integration/inspect.rs:39-47`, `tests/integration/store_mutations.rs:1163-1176,1702-1713`, `tests/integration/store_listing_history.rs:1035-1042`, `tests/integration/command_editor.rs:21`, `tests/fixtures/mod.rs:1007,1114`
- **Rationale**: PTY runners and `unsafe` helpers are well-centralized, but pockets of duplicated harness boilerplate remain: (1) the same ~10-line mock-`pi` shell snippet parsing `--session` and extracting `cwd` via `sed` is copy-pasted across at least 8 sites; (2) inline `git init` + `config user.*` + `add` + `commit` setup is repeated in 4 files (`command_editor.rs:21` also discards `init_tasks_repo`'s canonical `home` and passes `tmp.path()`); (3) trivial `BareRepoWorktreesLayout` wrappers appear in `store_mutations.rs:1163-1176`; (4) `tests/fixtures/mod.rs:1007` (`run_git`, 1,034 call sites) allocates and destroys a throwaway `TempDir` on every call when `HOME` is not supplied, and `commit_files` (`tests/fixtures/mod.rs:1114`, 56 call sites) spawns 3 `git` subprocesses + a `TempDir` per commit; (5) `invoke` is inconsistently aliased to `invoke_cli` in `merge.rs`/`merge_signing_and_sync.rs` vs `invoke_cli_with` in `cli.rs`/`presentation.rs`.
- **Recommended fix**: Add a small safe mock-`pi` script helper on `TestEnv` in `tests/fixtures/mod.rs` (keeping `#![deny(unsafe_code)]`), replace inline repo setup and `command_editor.rs::setup_repo` with `init_basic_repo`/`init_tasks_repo`, remove the redundant `BareRepoWorktreesLayout` wrappers, and standardize `invoke_cli`/`invoke_cli_with` imports.

#### 9. Stale port-era comments, broken section numbering, and mildly misleading module name
- **Location**: `tests/integration/store_mutations.rs:249,381,506,681,738,1054`, `tests/integration/launch_lifecycle.rs:337,501,656`, `tests/integration/sparse_merge.rs:1540`, `tests/integration/checkout_worktree_sh.rs`
- **Rationale**: No leftover `*_port.rs` filenames remain, and `tests/integration/checkout_worktree_sh.rs` tests the `tasks worktree` and `tasks sh` subcommands (though `worktree_and_sh.rs` would avoid mistaking `_sh` for a shell script). However, 10 tests carry leftover non-sequential comment numbering from earlier monolithic test buckets (e.g., `// 4a.`, `// 5a.`, `// 8a.`, `// 10.`, `// 11a.`, `// 12a.`, and `// 1., // 5., // 6., // 7.`), and ~15 comments still reference Go source files or Go test names (`matching Go internal/process/process.go:59-61`, `TestMergeHeadlinesUseDestinationWidth`, `expected Go preview output`, `Prospective-bootstrap parity`).
- **Recommended fix**: Renumber/clean comments when decomposing those mega-tests, replace obsolete Go-port references with direct behavioral invariants, and consider renaming `checkout_worktree_sh.rs` to `worktree_and_sh.rs`.

## Closed (2026-12-12T10:56:17Z)

Split approved findings into focused implementation tasks:

- `TASKS-510`: Eliminate wall-clock sleep coordination in cleanup integration TOCTOU tests (Finding 1)
- `TASKS-511`: Centralize PermissionsGuard and skip_if_root in tests/common and trim slow bulk-archive unit test (Findings 2, 6, and 7)
- `TASKS-512`: Decompose history_and_transactions.rs and split store_mutations.rs into domain-focused modules (Findings 3 part 4, 5 parts 1-2, 8 `BareRepoWorktreesLayout` wrappers, 9 `store_mutations.rs` comments)
- `TASKS-513`: Add shared mock-pi helper, unit-test launch progress parsing, and decompose launcher and presentation mega-tests (Findings 3 parts 1/5/6, 4 parts 1-2, 5 part 3 `launch_lifecycle`/`pi_launcher_workflows`, 8 mock-`pi` helper, 9 `launch_lifecycle.rs` comments)
- `TASKS-514`: Decompose merge, sparse-merge, discovery, and CLI/editor mega-tests and consolidate boilerplate (Findings 3 parts 2/3/7/8/9, 4 part 3, 5 parts 3-4, 8 inline repo setup and `invoke_cli`, 9 `sparse_merge.rs` comments)

Rejected/deferred:

- Finding 8 (partial: `run_git` per-call `TempDir` and `commit_files` subprocess consolidation in `tests/fixtures/mod.rs:1007,1114`): deferred because `run_git`'s per-call `TempDir` enforces ADR-0011 `HOME` isolation when no `HOME` is supplied and rewriting 1,034 call sites adds churn for marginal benefit.
- Finding 9 (partial: renaming `tests/integration/checkout_worktree_sh.rs` to `worktree_and_sh.rs`): rejected because the module covers checkout detection, `tasks worktree`, and `tasks sh`, so the existing name is accurate.
