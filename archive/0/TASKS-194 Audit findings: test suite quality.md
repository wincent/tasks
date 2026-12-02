# TASKS-194: Audit findings: test suite quality

Status: closed

## Description

Read-only audit of all 104 `*_test.go` files (45,366 lines), `internal/testutil/`, `bin/test*`, and `.github/workflows/ci.yml` at `HEAD` `5addfd8fbd20a665b9542a3c3b8a57617da80045`, evaluated against `docs/adrs/0011-test-suite-architecture-and-isolation.md` for zero-net-cost improvements.

The test suite is already well-engineered and largely aligned with ADR-0011 (high `t.Parallel()` adoption in `internal/cli` at 205/207 and `internal/store` at 91/94, clean process-boundary tests in `cmd/tasks`, strong `HOME` and `DisableSyncForTesting()` isolation). Real timing measurements and full-suite inspection reveal 11 verified opportunities to cut critical-path wall time (especially in `internal/git` and `internal/store`), eliminate 38+ avoidable `git` subprocesses, trim redundant Cartesian/non-regular-file matrices, and consolidate duplicated fixture helpers.

- High impact: 3
- Medium impact: 6
- Low impact: 2

## High Impact

### 1. `internal/git` sequential phase consumes 58% of package wall time (`3.68s` of `6.30s`), worsened by 18 sequential tests creating redundant repos inside loops

- **Locations**:
  - `internal/git/config_command_condition_test.go:11` (`TestCommandConditionsMatchWithoutReadingFalseTargets`, `0.27-0.38s` sequential)
  - `internal/git/config_command_condition_test.go:158` (`TestCommandConditionalTargetsValidateOnlyWhenActive`, `0.18-0.54s` sequential)
  - `internal/git/config_include_policy_test.go:166` (`TestCommandIncludeCrossTopologyCapture`, `0.10s` sequential)
  - `internal/git/signatures_test.go:108` (`TestSignaturesNativeDateFormats`)
  - Plus 14 additional sequential tests calling `fixture(t, ...)` or `Init(...)` inside `for`/`t.Run` loops (`detached_worktree_test.go:25,128,182`, `worktree_config_test.go:15,89`, `discovery_policy_test.go:12`, `config_include_policy_test.go:418,563`, `config_cache_optimization_test.go:190,364`, `config_environment_test.go:153,300`, `config_ownership_policy_test.go:109`, `config_command_condition_test.go:372`)
  - Production env reads blocking parallelism in 56/57 sequential tests: `internal/git/config_environment.go:432,477` (`GIT_CONFIG_COUNT`, `GIT_CONFIG_PARAMETERS`) and signature env lookups
- **Rationale**: Reconstructing the execution timeline from `go test -count=1 -json ./internal/git` shows `firstParallelContMs = 3680ms` out of `6299ms` total wall time: 57 sequential tests execute one by one (summing to `3.18s` of test elapsed time plus startup/pause overhead) before any of the 159 parallel tests begin, and all 159 parallel tests finish in `2.62s`. Inside those sequential tests, multiple read-only loops needlessly initialize a brand-new Git repository on every iteration: `TestCommandConditionalTargetsValidateOnlyWhenActive` creates 14 separate repos even though all 14 iterations only call `Open(root)` read-only; `TestCommandConditionsMatchWithoutReadingFalseTargets` creates 19 repos when 14 use an unmodified `main` repo and only 4 `HEAD` states are needed; `TestCommandIncludeCrossTopologyCapture` creates 6 repos when only external temp include files mutate; `TestSignaturesNativeDateFormats` creates 3 repos just to parse `GIT_AUTHOR_DATE`.
- **Recommended fix**: Immediately hoist read-only `fixture(t, false)` calls outside sequential subtest loops in `TestCommandConditionalTargetsValidateOnlyWhenActive` (14 -> 1 repo), `TestCommandConditionsMatchWithoutReadingFalseTargets` (19 -> 4 repos or 1 repo restoring `HEAD`), `TestCommandIncludeCrossTopologyCapture` (6 -> 1 repo), and `TestSignaturesNativeDateFormats` (3 -> 1 repo), removing ~38 redundant `git.Init` calls directly off the sequential critical path. For a larger structural speedup aligned with ADR-0011's `cli.IO.Env` design, consider an internal/unexported per-call env lookup seam in `internal/git` (defaulting to `os.Getenv` in production) so command-config and signature tests stop mutating process globals via `injectConfiguration`/`t.Setenv` and can run with `t.Parallel()`.

### 2. 38+ avoidable `git` CLI subprocesses in `internal/cli` and `internal/store` violate ADR-0011 and slow top tests

- **Locations**:
  - 22 `git update-index` subprocesses setting/clearing `--assume-unchanged`, `--skip-worktree`, or `160000` gitlinks: `internal/store/topics_test.go:196,205,208,227,324,490,499,585` (8 calls via `runStoreGit`), `internal/store/commit_test.go:558,572,573,577` (4 calls via `runStoreGit`), `internal/store/task_test.go:1149,1150` (2 calls via `runStoreGit`), `internal/cli/cleanup_destination_test.go:278,285,293,294,611,618,675,677` (8 calls via `systemGit`)
  - 16 routine fixture setup `systemGit` subprocesses in `internal/cli` with existing in-process equivalents: `internal/cli/cleanup_destination_test.go:803` (`worktree remove --force` where `fixtureRemoveWorktree` already exists at `internal/cli/git_fixture_test.go:235`), `internal/cli/cleanup_branches_test.go:77-78,84-85,88-89,151-152,300,318,320` (trivial `mv`/`merge --squash`/`revert`/`cherry-pick` commits where lines 160-167 already use `repo.WriteCommit(fixtureRootTree(...))`), `internal/cli/command_show_test.go:29` (`mv` replaceable by `os.Rename` + `fixtureEditIndex` + `stageFixtureFiles`), and `internal/cli/command_query_test.go:74-75` (`add -A` + `commit -m`, invoked 3 times = 6 subprocesses solely to set distinct `GIT_AUTHOR_DATE` vs `GIT_COMMITTER_DATE`)
- **Rationale**: ADR-0011 directs reserving `systemGit` strictly for genuine Git CLI interoperability fixtures and independent oracles. `internal/git/sparse_test.go:19` (`sparseIndexFixture`) already builds valid Git v3 index files with `AssumeValid`, `SkipWorktree`, `IntentToAdd`, `Stage`, and `Mode: 0160000` in-process in ~50us with zero subprocesses. Meanwhile, tests calling `runStoreGit` are among the slowest in `internal/store`: `TestWorkingTopicsWideStoreFallbackPreservesStorageExclusionAndFlags` (`1.09s` full / `0.42s` standalone), `TestCheckCleanBatchParityAndIsolation` (`0.95s` / `0.44s`), `TestRecordedTopicsReadsOnlyDirtyWorkingFiles` (`0.72s` / `0.37s`), and `TestCleanSelectedScopedToRequestedPaths` (`0.46s`). Genuine CLI interop/oracle calls (`pack-refs --all`, `git merge` conflict/resolution in `workflow_test.go:568-574`, `git config --worktree` in `topic_test.go:229`, and `git log` oracles in `command_slash_title_test.go:147` and `topic_test.go:329`) should be kept.
- **Recommended fix**: Add a tiny, dependency-free Git v3 index writer/flag-updater helper in `internal/testutil` (modeled on `internal/git/sparse_test.go:19` using `[20]byte` IDs so `testutil` does not import `internal/git`) and replace the 22 `git update-index` subprocesses in `internal/store` and `internal/cli` (optionally retaining 1 real `git update-index` interop check). Replace the 16 routine setup `systemGit` calls in `internal/cli/{cleanup_branches,cleanup_destination,command_show,command_query}_test.go` with `fixtureRemoveWorktree`, `repo.WriteCommit(fixtureRootTree(...))`, `commitImplementation`, `fixtureEditIndex`, and an author/committer timestamp variant of `commitFixtureFilesAt` (`internal/cli/git_fixture_test.go:424`).

### 3. Duplicated Git, index, file, symlink-resolved temp dir, and ownership-hook fixture helpers across 4 packages

- **Locations**:
  - Identical index editing and staging helpers: `editIndex`/`stageIndexFile`/`resetIndexEntry` (`internal/store/local_fixture_test.go:15-58`) vs `fixtureEditIndex`/`stageFixtureFiles`/`fixtureRestoreFile` (`internal/cli/git_fixture_test.go:351-415`)
  - Triplicated repo seeding and ref publishing: `seedMain` (`cmd/tasks/local_fixture_test.go:33`, `internal/cli/command_fixture_test.go:66`), `seedLocalTasks`/`seedLocalTaskHistory` (`cmd/tasks/local_fixture_test.go:57`, `internal/cli/local_fixture_test.go:10`, `internal/store/local_fixture_test.go:71`), and `publish`/`setRef` (`internal/git/native_test.go:80`, `internal/store/commit_test.go:36`, `internal/cli/command_fixture_test.go:147`)
  - Duplicated Git CLI wrappers: `runStoreGit` (`internal/store/topics_test.go:18-24`) vs `systemGit`/`systemGitEnv` (`internal/cli/git_fixture_test.go:21-43`)
  - Triplicated file read/write wrappers: `writeFile`/`readFile` (`internal/git/inspect_test.go:19`), `mustWrite`/`mustRead` (`internal/store/commit_test.go:22-35`), `writeSafetyFile`/`uiBytes` (`internal/cli/command_fixture_test.go:181-194`)
  - `filepath.EvalSymlinks(t.TempDir())` boilerplate repeated 21 times across 7 files (`internal/cli/cleanup_destination_test.go` 7x, `internal/git/worktrees_test.go` 5x, `internal/cli/worktrees_test.go` 4x, `internal/cli/cleanup_branches_test.go` 2x, `command_fixture_test.go`, `command_listing_test.go`, `editor_test.go`)
  - Ownership test hook `repositoryPathOwnedByCurrentUser` overridden inline 5 times with inconsistent restoration (manual assignment without `defer`/`t.Cleanup` at `internal/git/repository_format_safety_test.go:382-393`, `t.Cleanup` at `:424-437` and `:704-714`, `defer` at `internal/git/config_cache_optimization_test.go:741-751,770-780`)
- **Rationale**: Duplicated boilerplate inflates test maintenance cost and has already caused drift (for example, `repository_format_safety_test.go:393` restores the package global manually without `defer`/`t.Cleanup`, whereas the other 4 copies use `defer` or `t.Cleanup`).
- **Recommended fix**: Add `TempDir(t testing.TB) string` (returning `EvalSymlinks(t.TempDir())`), `WriteFile`, `ReadFile`, `RunGit`, and `WriteGitIndex` to `internal/testutil`. Extract a single `withUnownedPaths(t *testing.T, roots ...string)` helper using `t.Cleanup` in `internal/git/repository_format_safety_test.go` to replace all 5 inline `repositoryPathOwnedByCurrentUser` overrides. Extract shared `*git.Repository` fixture builders (`SeedBranch`, `SeedLocalTasks`, `PublishRef`, `EditIndex`, `StageFiles`) into a small test-only helper package (e.g., `internal/gittest`, avoiding any import cycle with `internal/testutil`) consumed by `internal/store`, `internal/cli`, and `cmd/tasks`.

## Medium Impact

### 4. Redundant Cartesian test matrices and repeated `SnapshotTree` walks in `internal/git/merge_preflight_quarantine_test.go`

- **Locations**: `internal/git/merge_preflight_quarantine_test.go:19` (`TestNativeMergePreflightQuarantinesEarlierBlobs`, 9 parallel subtests totaling `2.81 CPU-s` standalone) and `internal/git/merge_preflight_quarantine_test.go:123` (`TestNativeMergePreflightDefaultAndBuiltinDrivers`, 16 parallel subtests totaling `2.75 CPU-s` standalone)
- **Rationale**: `TestNativeMergePreflightDefaultAndBuiltinDrivers` runs the full 4x4 Cartesian product `{custom, text, binary, union} x {named, default, boolean, one-sided}` (16 full repos, 48 commits, 16 checkouts). For `attribute == "boolean"` (`content merge\n`), the boolean attribute overrides both named drivers and `merge.default`, so all 4 driver iterations exercise the identical code path; for `attribute == "one-sided"`, no 3-way merge runs at all, so all 4 driver iterations again exercise the identical fast-path. `TestNativeMergePreflightQuarantinesEarlierBlobs` runs the full 3x3 product `{loose, packed, alternate} x {driver, filter, existing-object}` (9 repos) and executes `for attempt := 0; attempt < 2; attempt++` with a full recursive `testutil.SnapshotTree` walk on every attempt (27 full repository tree snapshots).
- **Recommended fix**: Factor both matrices orthogonally (matching `internal/git/config_hasconfig_test.go:224`): run all 4 drivers for `named` + `default` plus 1 representative each for `boolean` and `one-sided` (16 -> 10 repos), and run `{loose, packed, alternate}` with `driver` plus `{filter, existing-object}` with `loose` (9 -> 5 repos), checking repeat-attempt idempotency once instead of 9 times.

### 5. Avoidable `t.Setenv("PATH", "/nonexistent")` blocks `t.Parallel()` in `internal/cli` and `internal/store`

- **Locations**: `internal/cli/local_bootstrap_test.go:13,29` (`TestInitRequiresExplicitLocalTaskHistory`), `internal/store/bootstrap_test.go:50,75` (`TestBootstrapExplicitLocalHistory`, `0.10s` sequential -- slowest sequential test in `internal/store`), `internal/store/signatures_test.go:46` (`TestMetadataRemainsUnsignedWithSigningPolicy`)
- **Rationale**: `TestInitRequiresExplicitLocalTaskHistory` is one of only 2 non-parallel tests out of 207 in `internal/cli`. It calls `t.Setenv("PATH", "/nonexistent")` solely to guard against subprocesses, contradicting ADR-0011 ("Pass per-test environment overrides into CLI tests via `cli.IO.Env` rather than mutating process-global state with `t.Setenv`"). Meanwhile `internal/store` has zero `os/exec` imports in production code, and OS-level exec denial is already verified in `cmd/tasks/denial_test.go`; setting `t.Setenv("PATH", "/nonexistent")` in `TestBootstrapExplicitLocalHistory` is a no-op that solely prevents `t.Parallel()`.
- **Recommended fix**: Switch `TestInitRequiresExplicitLocalTaskHistory` to `invokeEnv` with `testutil.EnvWithOverrides(nil, "PATH=/nonexistent")` and add `t.Parallel()`. Remove the dead `t.Setenv("PATH", "/nonexistent")` from `TestBootstrapExplicitLocalHistory` (and `TestMetadataRemainsUnsignedWithSigningPolicy`) and add `t.Parallel()` to `TestBootstrapExplicitLocalHistory`.

### 6. Missing `t.Parallel()` on isolated crypto oracle tests and subtests in `internal/adapters/signing/real_crypto_test.go`

- **Locations**: `internal/adapters/signing/real_crypto_test.go:169` (`TestCryptoAgentShutdownClassification`, 10 pure unit subtests), `:426` (`TestRealCryptoGitParity`, 3 subtests: `openpgp`, `ssh`, `x509`), `:521` (`TestRealCryptoOpenPGPExpirationGitMergeParity`, 2 subtests: `signature`, `key`)
- **Rationale**: `newCryptoFixture` (`real_crypto_test.go:34-80`) creates a dedicated temp directory (`/tmp/task-crypto-*`), isolates `GNUPGHOME` and agent variables strictly inside `f.env` (never calling `t.Setenv`), and runs its own supervised `gpg-agent` socket in `f.home`. When `TASK_CRYPTO_ORACLE=1` is enabled, all 5 heavy real-crypto subtests currently run completely sequentially despite being 100% isolated.
- **Recommended fix**: Add `t.Parallel()` to all 3 top-level tests and to the 5 subtests of `TestRealCryptoGitParity` and `TestRealCryptoOpenPGPExpirationGitMergeParity`.

### 7. Fixed 125ms wall-clock `time.Sleep` in `internal/git/index_test.go:877` contradicts ADR-0011

- **Location**: `internal/git/index_test.go:861,877` (`TestRepositoryValidateIndexFormatCache`, `0.18-0.22s`)
- **Rationale**: Line 877 sleeps `time.Sleep(state.RacyStatMargin + 25*time.Millisecond)` (`125ms`) to settle `sharedIndexFormatCache`, contradicting ADR-0011 ("Do not use fixed wall-clock sleeps"). Directly above it, `TestValidateIndexFormatCacheSettledReuseAndInvalidation` (`index_test.go:495-860`) already verifies racy-stat settlement, reuse, and eviction deterministically via `indexFormatCache{now: ...}` and `testutil.SettledAfter(...)` with zero sleep.
- **Recommended fix**: Allow `Repository` (or a package-internal test option) to inject an `indexFormatCache` with a deterministic clock using `testutil.SettledAfter`, removing the `125ms` wall-clock sleep while preserving end-to-end `r.AuditIndex()` cache integration coverage.

### 8. Excessive uncached libgit2 mutex contention in `TestHistoryIndependenceCacheConcurrent` (`1.38s` full / `0.36s` standalone -- slowest test in `internal/store`)

- **Location**: `internal/store/independence_test.go:240-301` (`TestHistoryIndependenceCacheConcurrent`)
- **Rationale**: The test runs 8 goroutines x 24 commits x 2 `cache.check` calls = 384 checks against a single `*git.Repository`, including 192 identical uncacheable `related` commit checks that serialize on the repository mutex and invoke `repo.MergeBases` through cgo on every single loop iteration.
- **Recommended fix**: Reduce to 4 goroutines x 12 orphans (`bound = 8` still forces continuous eviction) and check `related` periodically (e.g., every 4th iteration) rather than 192 redundant identical uncached walks, cutting ~70% of CPU time while preserving full concurrency/eviction/rejection race coverage.

### 9. Redundant multi-repo non-regular-file matrices re-testing shared primitives

- **Locations**: `internal/cli/cleanup_branches_test.go:358-445` (`TestReadBranchReservationRejectsSymlinkFIFOAndDirectory`), `internal/store/bootstrap_test.go:298-347` (`TestIgnoreCheckoutAtRejectsSymlinkFIFOAndDirectory`) vs `:349-432` (`TestOpenRegularAppendRejectsSymlinkFIFOAndDirectory`) and `internal/store/commit_test.go:469` (`TestRegularContentsRejectsSymlinkFIFOAndDirectory`)
- **Rationale**: In `TestReadBranchReservationRejectsSymlinkFIFOAndDirectory`, lines 358-393 already unit-test `readBranchReservation` across all 4 non-regular types (`symlink`, `dangling`, `fifo`, `directory`); lines 396-444 then build 3 full Git repos + 3 detached worktrees + 6 `cleanup` runs (`symlink`, `dangling`, `fifo`) all exercising the same `readBranchReservation` call on `BISECT_START`. In `internal/store/bootstrap.go:82`, `ignoreCheckoutAt` calls `regularContents(path)` before ever reaching `openRegularAppend(path, 0644)` at line 96; because `regularContents` (`internal/store/commit.go:48`) is a thin wrapper around `state.ReadRegularInfo` (already exhaustively tested in `internal/state/state_test.go:625` and `internal/store/commit_test.go:469`), the 4-way matrix in `TestIgnoreCheckoutAtRejectsSymlinkFIFOAndDirectory` never exercises `openRegularAppend` and purely re-tests `regularContents`.
- **Recommended fix**: Trim the end-to-end loop in `TestReadBranchReservationRejectsSymlinkFIFOAndDirectory` to 1 representative non-regular type (e.g., `fifo`) to prove `cleanup` wiring without building 2 extra repos/worktrees. Trim `TestIgnoreCheckoutAtRejectsSymlinkFIFOAndDirectory` to 1 representative exclude-file case (plus an `info/` directory symlink check targeting `bootstrap.go:78`), relying on `TestOpenRegularAppendRejectsSymlinkFIFOAndDirectory` and `TestRegularContentsRejectsSymlinkFIFOAndDirectory` for the full non-regular matrix.

## Low Impact

### 10. Monolithic test files and 250-382 line test functions hinder navigability and failure localization

- **Locations**: `internal/git/inspect_test.go` (2,969 lines covering `DescribeChanges`, `Head`/`PeelCommit`, `References`, `HistoryPaths`, `TreeTicketEntries`, `Status`/`StatusPaths`, `ReadableDirectories`), `internal/cli/command_status_watch_test.go` (1,721 lines mixing pure duration/clamping unit tests, cache/racy-stat tests, and PTY integration tests), and monolithic functions (`internal/git/repository_format_safety_test.go:1131` at 382 lines and `:403` at 284 lines, `internal/git/index_test.go:495` at 366 lines, `internal/git/sparse_transitions_test.go:202` at 276 lines, `internal/git/merge_preflight_quarantine_test.go:533` at 272 lines, `internal/git/config_cache_optimization_test.go:658` at 261 lines)
- **Rationale**: Mixing unrelated subsystems in 1,700-3,000 line files and packing 5-10 distinct scenarios into 300-line sequential test bodies makes targeted `-run` filtering, parallel scheduling, and maintenance harder than necessary.
- **Recommended fix**: Split `internal/git/inspect_test.go` along production file boundaries (`references_test.go`, `history_test.go`, `status_test.go`), separate pure timer/clamping unit tests from PTY/cache integration tests in `internal/cli/command_status_watch_test.go`, and break the 300+-line monoliths into focused helper/subtest blocks.

### 11. `bin/test-publish-release` (`4.51s`) re-copies template fixtures on every rejection case and repeats `bin/test-release-notes` assertions

- **Location**: `bin/test-publish-release:113-250`
- **Rationale**: Measured wall time is `4.51s` (slower than `bin/test-release-notes` at `2.13s`). Every one of its 16 sequential cases calls `setup_assets` (`rm -rf` + `cp -R` + `cp`) even for the 7 cases that do not mutate `$work/assets` at all (tag move, attestation failure, existing release, missing draft ID, digest mismatch, state mismatch, custom `GITHUB_SERVER_URL`). It also duplicates exact full-body Markdown diffing and `GITHUB_SERVER_URL` trailing-slash stripping already verified by `bin/test-release-notes:33-63`.
- **Recommended fix**: Reset only mock state (`reset_mock`) for read-only asset cases instead of re-copying `$work/template` 7 unnecessary times, and keep the release-notes check in `bin/test-publish-release` focused on verifying that `publish-release` passes rendered notes to `gh release create` and cleans up the temp notes file.

## Audit Verification

- Audited revision: `5addfd8fbd20a665b9542a3c3b8a57617da80045` (clean working tree, zero source modifications).
- Ran `go test -count=1 -json` on 9 packages (`internal/git`: `6.299s`, `internal/store`: `2.216s`, `internal/adapters/signing`: `0.681s`, `internal/process`: `0.657s`, `internal/testutil`: `0.655s`, `internal/tail`: `0.640s`, `internal/state`: `0.636s`, `internal/config`: `0.365s`, `internal/query`: `0.361s`) -- all passed.
- Could not execute `go test` on `internal/cli`, `internal/terminal`, or `cmd/tasks` in the sandbox due to external `GOMODCACHE` read permissions (`github.com/rivo/uniseg`); those 3 packages were audited via full source inspection.
- Ran `bin/test-release-notes` (`2.13s`, passed) and `bin/test-publish-release` (`4.51s`, passed); `bin/test-release-tag` failed in sandbox (`gpg-agent` IPC socket denied) and was audited via source inspection.

## Closed (2026-12-02T10:28:14Z)

Split approved findings from this test suite quality audit into focused implementation tasks:

- `TASKS-215`: Hoist read-only fixtures out of sequential test loops in internal/git (finding #1, test-only loop hoisting)
- `TASKS-216`: Consolidate duplicated test fixture helpers into internal/testutil and internal/gittest (finding #3, plus `WriteGitIndex` foundation for finding #2)
- `TASKS-217`: Replace avoidable git CLI subprocesses in internal/store and internal/cli tests with in-process helpers (finding #2)
- `TASKS-218`: Factor Cartesian merge-preflight test matrices and remove fixed time.Sleep in internal/git tests (findings #4 and #7)
- `TASKS-219`: Parallelize internal/store bootstrap tests and reduce redundant work in bootstrap_test.go and independence_test.go (findings #5 `internal/store`, #8, and #9 `internal/store`)
- `TASKS-220`: Parallelize isolated tests in internal/cli and internal/adapters/signing and trim cleanup_branches_test.go matrix (findings #5 `internal/cli`, #6, and #9 `internal/cli`)
- `TASKS-221`: Avoid unnecessary fixture copies and duplicated notes checks in bin/test-publish-release (finding #11)

Deferred findings:

- Finding #10 (splitting monolithic test files `internal/git/inspect_test.go`, `internal/cli/command_status_watch_test.go`, and six 260-382 line test functions): deferred because pure structural file/function splitting creates high diff churn and merge conflicts with active tasks without improving runtime or coverage; better handled opportunistically when editing those areas.
- Finding #1 optional production env-lookup seam in `internal/git`: deferred until after measuring wall-time gains from test-only fixture hoisting (`TASKS-215`), keeping production `internal/git` environment handling untouched and strictly aligned with ADR-0008.
