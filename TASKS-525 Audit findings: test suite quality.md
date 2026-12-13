# TASKS-525: Audit findings: test suite quality

Status: closed

## Description

Read-only test suite quality audit across `tests/` (30 modules in `tests/integration.rs`, `tests/fixtures/mod.rs`, `tests/common/mod.rs`, `tests/state_bare_relative_paths.rs`), unit tests across `src/`, and `bin/test*` release/test scripts at `HEAD` `08cc973e3c9f20f30ba59afccfbea4fa6321a3d4`, evaluated against `docs/adrs/0011-test-suite-architecture-and-isolation.md`, `docs/adrs/0014-unsafe-rust-posture.md`, and `docs/adrs/0005-minimize-dependency-footprint.md`.

Observed baseline: 659 Rust `#[test]` functions (230 unit in 4.52s, 433 active + 1 `#[ignore]` integration in 54.12s, 1 `state_bare_relative_paths` in 0.02s; 64.5s wall total), plus `bin/test-release` (4.86s under clean env). ADR-0014 `unsafe` boundaries, Rust process-global env/CWD isolation, module naming, and Rust prerequisite handling are clean. Eight actionable findings were verified:

- High impact: 1
- Medium impact: 5
- Low impact / info: 2

## High Impact

### 1. Host-environment isolation leaks in `bin/test-release-*` scripts (ADR-0011 violation)

- **Locations**: `bin/test-release-notes:90, 142` (`case_normal_render`, `case_real_v040`), `bin/test-publish-release:86-91`, `bin/test-release-tag:26-32`, and `bin/test-package-release:26-32`.
- **Rationale**: `bin/test-release-notes` and `bin/test-publish-release` do not unset `GITHUB_SERVER_URL` (read at `bin/render-release-notes:224`), causing reproducible failures under `GITHUB_SERVER_URL=https://ghes.example.invalid`. `bin/test-release-tag` and `bin/test-package-release` omit `GIT_CONFIG`, `GIT_ATTR_NOSYSTEM=1`, `GIT_DISCOVERY_ACROSS_FILESYSTEM`, `GIT_AUTHOR_DATE`, `GIT_COMMITTER_DATE`, `GIT_TEMPLATE_DIR`, `GIT_NAMESPACE`, `GIT_GRAFT_FILE`, `GIT_REPLACE_REF_BASE`, and `GIT_NO_REPLACE_OBJECTS` (compare `SCRUBBED_ENV_VARS` in `tests/fixtures/mod.rs:28-54`), causing reproducible aborts under `GIT_CONFIG=/nonexistent/gitconfig`. `bin/test-release-tag` also does not unset `RELEASE_CHANGES_FILE` (read at `bin/check-release-tag:63`), causing 4 test cases to fail under `RELEASE_CHANGES_FILE=/nonexistent/CHANGES.md`.
- **Recommended fix**: Unset `GITHUB_SERVER_URL` at the top of `bin/test-release-notes` and `bin/test-publish-release`; unset `RELEASE_CHANGES_FILE` in `bin/test-release-tag`; and expand the `unset` + `export` block in `bin/test-release-tag` and `bin/test-package-release` to match `SCRUBBED_ENV_VARS` in `tests/fixtures/mod.rs` (including `GIT_CONFIG` and `export GIT_ATTR_NOSYSTEM=1`).

## Medium Impact

### 2. Oversized multi-fixture mega-tests in `tests/integration/merge_hooks.rs` dominate critical-path runtime and mix non-hook coverage

- **Locations**: `tests/integration/merge_hooks.rs:1344-1704` (`build_merge_commit_honors_onbranch_and_worktree_merge_attributes_crlf_and_guards`: 361 lines, 5 independent `TempDir::new()` / `init_tasks_repo` setups, 48 `run_git` + 10 `invoke_cli` calls, 2.70s seq / 4.45s under 4-worker load — single slowest test in the suite), `tests/integration/merge_hooks.rs:1161-1342` (`build_merge_commit_honors_dest_worktree_config_hooks_and_sparse_checkout`: 182 lines, 2 `TempDir` setups, 1.73s seq / 2.68s parallel), and `tests/integration/merge_hooks.rs:971-1159` (`build_merge_commit_honors_onbranch_hooks_path_and_relative_hooks_dir`: 189 lines, 2 `TempDir` setups, 1.57s seq / 2.37s parallel).
- **Rationale**: `merge_hooks` is the 2nd slowest integration module (5.48s for 16 tests) largely because these 3 tests serialize 9 independent repository setups into 3 `#[test]` functions, preventing `cargo test` from parallelizing them and masking later subcase failures. Moreover, 3 of the 4 numbered cases in lines 1344-1704 (`merge=union`, external merge driver guard, external filter guard) test merge attributes/filter/CRLF config rather than merge hooks.
- **Recommended fix**: Split each independent `{ let tmp = TempDir::new()... }` block into its own `#[test]` function, and relocate the non-hook merge attributes, external merge driver/filter refusal, and CRLF tests to `tests/integration/merge.rs` (or a dedicated `tests/integration/merge_attributes_and_config.rs` module).

### 3. Additional oversized multi-topic mega-tests hurting failure localization and parallelism

- **Locations**: `tests/integration/store_listing_history.rs:27-158` (`open_validates_tasks_checkout_symbolic_target_and_non_regular_config`, 7 independent `TempDir` repos, 1.53s) and `1297-1422` (`open_and_ensure_checkout_allow_missing_default_target_and_reject_ref_errors_and_casing_mismatch`, 4 `TempDir` repos); `tests/integration/discovery.rs:2865-3264` (400 lines, 6 sections), `2410-2680` (271 lines, 5 sections), `1357-1586` (230 lines, 3 sections), and `2682-2863` (182 lines, 6 sections); `tests/integration/inspect.rs:1096-1406` (311 lines, 4 sections) and `1408-1634` (227 lines, 5 sections); `tests/integration/merge_signing_and_sync.rs:666-931` (`create_tasks_commit_resolves_relative_signers_and_keys_in_common_dir`, 266 lines, 1.79s, 3 sequential signer configs); and `tests/integration/worktrees.rs:1584-1816` (233 lines, 3 sections), `1950-2173` (224 lines, 4 sections), and `1125-1330` (206 lines, 5 sections).
- **Rationale**: Serializing multiple independent `TempDir` repos or 200-400-line multi-section scenarios inside single `#[test]` functions hurts per-test parallelism and masks later subcase failures when an earlier assertion fails.
- **Recommended fix**: Split multi-`TempDir` tests (`store_listing_history.rs:27-158`, `store_listing_history.rs:1297-1422`, `merge_signing_and_sync.rs:666-931`) into one `#[test]` per independent scenario, and decompose the 200-400-line multi-section tests in `discovery.rs`, `inspect.rs`, and `worktrees.rs` along their numbered sections using small module-local fixture helpers where shared setup exists.

### 4. Overloaded / mixed-domain integration test modules and misplaced tests

- **Locations**: `tests/integration/discovery.rs` (3,315 lines, 39 tests — mixes upward discovery/ownership at lines 20-306, 1043-1356, 2181-3277; Git config/includes/XDG at lines 307-1042, 1358-1671, 3279-3315; and `.gitignore`/`.gitattributes`/`info/` preflight at lines 1672-2180 with 9 tests + 3 dedicated helpers); `tests/integration/store_listing_history.rs` (1,422 lines — mixes 548 lines of `TaskStore::open`/`ensure_checkout` validation at lines 27-158, 1033-1422 with listing/history queries); and misplaced tests at `tests/integration/transactions.rs:943-1044` (`validate_index_format_bytes_and_edit_tree`), `tests/integration/inspect.rs:961-1095` (`remove_worktree_nested_repo_scan_skips_symlink_dirs_and_fails_closed_on_unreadable_dirs`), and `tests/integration/merge_signing_and_sync.rs:666-931` (`create_tasks_commit_resolves_relative_signers_and_keys_in_common_dir`).
- **Rationale**: Catch-all/overloaded test files mix unrelated subsystems and hide domain tests in surprising modules.
- **Recommended fix**: Decompose `tests/integration/discovery.rs` into `discovery.rs`, `discovery_config.rs`, and `excludes_attributes_preflight.rs`; split `TaskStore::open`/`ensure_checkout` validation out of `store_listing_history.rs` into `store_open_and_bootstrap.rs`; and move the misplaced tests to their owning domain modules while preserving `tests/integration.rs` single-binary consolidation.

### 5. Redundant repo setup and avoidable subprocess overhead in slow integration tests and fixtures

- **Locations**: `tests/integration/inspect.rs:522-631` (`validate_index_format_wired_into_inspect_sparse_merge_and_store`, 2.06s), `tests/integration/discovery.rs:3278-3315` (`git_config_nosystem_env_parsed_case_insensitively`), `tests/fixtures/mod.rs:1034-1055` (`run_git_env`/`run_git`/`run_git_stdin`, 1,116 call sites), `src/lib.rs:76-100` (`test_git::run_git_env`/`run_git_stdin`), and `tests/fixtures/mod.rs:1511-1523` (`add_task_worktree`).
- **Rationale**: `inspect.rs:522-631` rebuilds 3 full Git repos + `TaskStore::init` (~36 `git` calls) in a loop over `(link, sdir, XXXX)` plus a 4th repo for live `--split-index` already covered at line 633. `discovery.rs:3278-3315` spawns the compiled `tasks` binary 16 times sequentially solely to test boolean parsing of `GIT_CONFIG_NOSYSTEM`. `run_git` creates and deletes a fresh throwaway `TempDir` on every call despite `GIT_CONFIG_GLOBAL=/dev/null` and `GIT_CONFIG_NOSYSTEM=1`, and `add_task_worktree` spawns 2 `git` processes (`branch` + `worktree add`) instead of 1 (`worktree add -b`).
- **Recommended fix**: Reuse one initialized repo across the 3 index-extension mutations in `inspect.rs:522-631` (saving/restoring index bytes) and drop the duplicate 4th live-split-index repo; move exhaustive 16-variant `GIT_CONFIG_NOSYSTEM` boolean parsing to a unit test in `src/discovery.rs` while keeping 2 subprocess probes (`"TRUE"` and `"FALSE"`) in integration; collapse `add_task_worktree` to `git worktree add -b`; and eliminate per-call `TempDir::new()` churn in `run_git`/`run_git_stdin` (e.g., via a shared read-only empty directory or reusing the test's `home` dir).

### 6. Residual harness friction and duplicated boilerplate (`TestEnv` PTY API, `BareContainerFixture::run_in`, inline fake signers)

- **Locations**: `tests/fixtures/mod.rs:1925-1942` (`TestEnv::run_tasks_in_pty`), `tests/integration/presentation.rs:470-478, 756-762` (`run_styled_pty_in_env`), `tests/integration/tail.rs:18-44` (`pty_cfg`), `tests/integration/bare_worktrees_layout.rs:661-673` (`BareContainerFixture::run_in`), and inline fake GPG/SSH signer shell scripts across `tests/integration/merge_signing_and_sync.rs:66-70, 535-546, 717-728, 804-827`, `tests/integration/bare_worktrees_layout.rs:483-489`, and `tests/integration/signing.rs:19-46, 263-294`.
- **Rationale**: `TestEnv::run_tasks_in_pty` hardcodes `("NO_COLOR", "1")`, forcing callers needing styled PTY output to bypass `TestEnv` with per-file wrappers. `BareContainerFixture::run_in` duplicates `run_tasks_piped` while omitting `Stdio::null()`. Identical fake signer shell scripts are repeated inline across three modules.
- **Recommended fix**: Add a configurable styled PTY helper on `TestEnv` and remove per-file PTY wrappers in `presentation.rs` and `tail.rs`; delegate `BareContainerFixture::run_in` to `run_tasks_piped`; and centralize safe fake-signer script helpers in `tests/fixtures/mod.rs` (preserving `#![deny(unsafe_code)]`).

## Low Impact / Info

### 7. Silent zero-assertion skips for `is_case_insensitive_fs` guards on Linux-only CI

- **Locations**: `tests/integration/store_listing_history.rs:1394-1421` (also `tests/integration/store_mutations.rs:411`, `tests/integration/worktrees.rs:1704`, `tests/integration/transactions.rs:425`, and `.github/workflows/ci.yml:17`).
- **Rationale**: `store_listing_history.rs:1394-1421` initializes a full repo via `init_tasks_repo_with` before checking `if is_case_insensitive_fs(&opened.common_dir)` with no `else` branch or diagnostic. Because CI runs only on `ubuntu-26.04`, all four APFS/case-insensitive assertion blocks are silently skipped in CI.
- **Recommended fix**: Check `is_case_insensitive_fs(tmp.path())` before repo setup in `store_listing_history.rs:1394-1421` and emit a skip diagnostic consistent with `skip_if_root`.

### 8. Pure parsing/formatting modules with zero `src/` unit tests exercised only through `tests/integration/`

- **Locations**: `src/cli/args.rs` (1,233 lines, 0 unit tests; exercised via `tests/integration/cli.rs:537-768, 1147-1280`) and `src/transactions.rs` (1,482 lines, 0 unit tests; synthetic header/index byte parsing exercised via `tests/integration/transactions.rs:532-669, 943-991`).
- **Rationale**: Exercising deterministic in-memory CLI argument parsing, help formatting, and synthetic commit/index byte validation only through the consolidated integration binary slows down `cargo test --lib` feedback.
- **Recommended fix**: Move pure in-memory parsing/formatting checks into `#[cfg(test)]` unit tests in `src/cli/args.rs` and `src/transactions.rs`, retaining E2E CLI dispatch and real `git` interoperability oracle tests in `tests/integration/`.

## Closed (2026-12-13T09:20:15Z)

Split into focused tasks:

- TASKS-541: Scrub host GITHUB_SERVER_URL, RELEASE_CHANGES_FILE, and GIT_* env vars in bin/test-release-* (Finding 1)
- TASKS-542: Streamline test fixture Git/PTY/fake-signer boilerplate in tests/fixtures/mod.rs and src/lib.rs (Findings 5 [fixture parts] and 6)
- TASKS-543: Split tests/integration/merge_hooks.rs mega-tests and relocate non-hook merge attribute tests (Finding 2)
- TASKS-544: Decompose tests/integration/discovery.rs into cohesive domain modules and split mega-tests (Findings 3, 4, and 5 [discovery.rs])
- TASKS-545: Split store_open_and_bootstrap.rs from store_listing_history.rs, decompose mega-tests, and relocate store signing tests (Findings 3, 4, and 7 [store_listing_history.rs pre-setup skip guard])
- TASKS-546: Decompose mega-tests and redundant index-format setup across inspect, worktrees, and transactions integration tests (Findings 3, 4, and 5 [inspect.rs])

Rejected or deferred:

- Finding 7 (adding a macOS CI job in `.github/workflows/ci.yml` for APFS case-insensitive branches): deferred as a CI infrastructure/cost policy decision outside a code-hygiene sweep; the wasted repo setup before the skip in `tests/integration/store_listing_history.rs:1394-1421` is addressed in TASKS-545.
- Finding 8 (migrating pure parsing/formatting tests from `tests/integration/{cli,transactions}.rs` into `src/cli/args.rs` and `src/transactions.rs`): deferred because those integration tests already run quickly, and moving ~400+ lines of test code into `src/cli/args.rs` (1,233 lines) and `src/transactions.rs` (1,482 lines) adds low-value churn and pushes both files closer to ADR-0015's ~2,000-line single-read threshold.
