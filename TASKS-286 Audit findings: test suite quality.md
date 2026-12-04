# TASKS-286: Audit findings: test suite quality

Status: closed

## Description

Read-only audit of the entire test suite at `HEAD` `cd8289f83615625f7686e4544b899a4c3dd72e8f`, aligned with `docs/adrs/0011-test-suite-architecture-and-isolation.md` and `docs/adrs/0005-minimize-dependency-footprint.md`.

## Verdict

The test suite is well-aligned with ADR-0011 and ADR-0005 (full `go test -count=1 ./...` in `19.46s` wall, `bin/test-release` in `2.33s` wall, proper host/Git isolation, `DisableSyncForTesting` boundaries, ForkLock-safe PTY/FD helpers, zero fixed coordination sleeps, stdlib only). Concrete speedup and consolidation wins exist in `internal/cli` setup (`createTask` accounts for ~20% of package CPU), `internal/git` sequential `t.Setenv` tests (>50% of package wall time), `cmd/tasks` helper duplication, `command_status_watch_test.go` harness boilerplate, and `internal/store` wide-fixture setup.

## Measured Timings & Profiles (16-core macOS host, `-count=1`)

- Full Go suite (`go test -count=1 ./...`): `19.46s` wall (`user 13.24s`, `sys 135.08s`); `bin/test-release`: `2.33s` wall.
- Standalone package timings: `internal/cli` `11.64s` (246/248 parallel), `internal/git` `5.53s` (199/261 parallel; `3.34s-3.70s` in the 62-test sequential phase), `cmd/tasks` `2.30s` (11/11 parallel), `internal/store` `2.12s` (106/109 parallel), `internal/state` `0.63s`, `internal/adapters/signing` `0.60s`, `internal/testutil` `0.59s`, `internal/gittest` `0.59s`, remaining packages `0.36s-0.54s`.
- CPU profiles: in `internal/cli` (`84.69s` samples), `cli.createTask` consumes `16.63s` (`19.64%`) and `cli.writeTask`/`store.(*Session).CommitFiles` consumes `19.77s` (`23.34%`); in `internal/git` (`27.26s` samples), `git.Init` consumes `6.80s` (`24.94%`) and `t.TempDir()` cleanup `5.15s` (`18.89%`).

## Findings

### High Impact

1. **High setup cost from repeated `run(..., "create", ...)` and multi-commit `MoveTasks` loops in `internal/cli`** (`internal/cli/command_listing_test.go:500` `TestListWideSelectionPreservesMarkersAndStorageExclusion` `1.64s`, `internal/cli/cleanup_destination_test.go:853` `TestCleanupPreviewBatchesCleanlinessAndMatchesApply` `1.50s`, `internal/cli/command_status_watch_test.go:1303` `TestWatchStatusCumulativeExecutionTimeAndCrashCapping` `0.69s`, `internal/cli/cleanup_destination_test.go` `TestCleanupPreviewReusesDestinationsAcrossMultipleBranches` `0.62s`)
   - **Rationale**: `createTask` consumes `19.64%` (`16.63s` cum) of `internal/cli` CPU across 285 `run("create")` calls versus only 3 `seedTaskTexts` calls (`internal/cli/command_fixture_test.go:161`). `TestListWideSelectionPreservesMarkersAndStorageExclusion` (#2 slowest test) commits 140 files via `session.CommitFiles` and then calls `session.MoveTasks` to archive 70 of them; `TestCleanupPreviewBatchesCleanlinessAndMatchesApply` (#4 slowest) runs `run("create")` 9 times in a loop plus 3 more commit/archive cycles before testing `cleanup` preview/apply parity.
   - **Recommended fix**: Use the existing `seedTaskTexts(t, repo, files)` helper (writing active and `archive/<bucket>/...` files onto `refs/heads/tasks` in one commit, as in `internal/cli/command_query_test.go:24,215`) followed by `run(t, root, "init")` or `store.Open` in multi-task setup tests not directly testing `create` or `archive`.

2. **Sequential `t.Setenv` bottleneck accounts for >50% of `internal/git` wall time (including two tests with redundant empty env clears)** (`internal/git/config_cache_optimization_test.go:17-20` `TestConfigurationEffectiveCacheInvalidation` `0.20s`, `internal/git/config_cache_optimization_test.go:283-286` `TestConfigurationEffectiveReuseFreshnessAndRecords` `0.06s`, plus 58 sequential tests across `internal/git/config_*_test.go`, `worktree_config_test.go`, `detached_worktree_test.go`, `discovery_policy_test.go`, and `signatures_test.go` totaling `3.70s` sequential wall time)
   - **Rationale**: In `internal/git`, 199 parallel tests finish in ~`2.2-4.4s` across 16 cores while 60 tests run serially due to `injectConfiguration(t, ...)` / `t.Setenv`. Two of them (`TestConfigurationEffectiveCacheInvalidation` and `TestConfigurationEffectiveReuseFreshnessAndRecords`) only call empty `injectConfiguration(t)` and `t.Setenv("GIT_CONFIG_PARAMETERS", "")`, which `internal/git/main_test.go:11` (`testutil.RunWithIsolatedHome`) already clears.
   - **Recommended fix**: Immediately remove the redundant empty clears in `TestConfigurationEffectiveCacheInvalidation` and `TestConfigurationEffectiveReuseFreshnessAndRecords` and add `t.Parallel()` to both. Longer term, consider a narrow package-internal env-lookup seam in `internal/git/config_environment.go` (defaulting to `os.LookupEnv`, mirroring `cli.IO.Env` in ADR-0011) so the remaining 58 env-injecting tests can run in parallel while keeping a small sequential subset covering default process-env reading.

### Medium Impact

3. **Duplicated fixture, PTY-launcher, and FIFO-gate boilerplate across `cmd/tasks/*_test.go`** (`cmd/tasks/local_fixture_test.go:11`, `cmd/tasks/main_test.go:46, 125, 137`, `cmd/tasks/background_test.go:49, 131, 154, 163, 382, 438, 451, 528, 536, 568, 593`, `cmd/tasks/parallel_test.go:49, 103, 129, 146, 283, 298, 315`, `cmd/tasks/status_watch_test.go:42`)
   - **Rationale**: `.git/info/exclude` setup is duplicated 8 times after `seedRepo(t)`, self-reexec `pi` symlink directory setup 7 times, the ~30-line PTY-attached subprocess + `syncBuffer` drain launcher 4 times, and the signal-aware FIFO gate wait 3 times.
   - **Recommended fix**: Consolidate into small package-local helpers in `cmd/tasks/local_fixture_test.go` (write `info/exclude` inside `seedRepo`, add `piToolDir(t)`, `startPTYCommand(t, width, ...)`, and `waitGateOrSignal(path)`), removing ~180 lines of copy-pasted boilerplate without changing package boundaries.

4. **Heavy harness boilerplate and repeated read-only repo setup in `internal/cli/command_status_watch_test.go`** (`internal/cli/command_status_watch_test.go:2072-2628` `TestWatchStatusProgramStatusTransitions`, `internal/cli/command_status_watch_test.go:2630-2799` `TestStatusWatchProgramStatusGating`)
   - **Rationale**: `TestWatchStatusProgramStatusTransitions` (556 lines) repeats a 35-45 line `CapturePTY` + `watchClock` + `NewInspector` + `ProgramStatus` + `watchStatus` harness across 8 subtests, and `TestStatusWatchProgramStatusGating` spins up 5 separate Git repos and tasks for strictly read-only `status --watch` gating checks that only vary `XDG_CONFIG_HOME`/`Env`.
   - **Recommended fix**: Extract a local watch program-status scenario runner helper in `command_status_watch_test.go` and share one read-only active-task fixture across the 5 parallel subtests of `TestStatusWatchProgramStatusGating`.

5. **Slow wide-store setup in `internal/store/topics_test.go`** (`internal/store/topics_test.go:497-527` `TestWorkingTopicsWideStoreFallbackPreservesStorageExclusionAndFlags`, `0.96s`, ~45% of `internal/store`'s `2.12s` standalone wall time)
   - **Rationale**: Setup commits 80 tickets via `session.CommitFiles` and archives 1 via `session.MoveTasks` purely to exceed `statusPathsLiteralThreshold = 64`.
   - **Recommended fix**: Seed 66 root tickets and 1 `archive/0/` ticket directly onto `refs/heads/tasks` with `WriteTree`/`WriteCommit` + `gittest.PublishRef` before calling `session.Ensure()`, exercising the exact same wide-store fallback in a single checkout.

### Low Impact

6. **Duplicated parallel bash case runner across release test scripts** (`bin/test-publish-release:1-162`, `bin/test-release-notes:1-66`, `bin/test-release-tag:1-145`)
   - **Rationale**: All three scripts repeat ~40 lines of `cleanup()`, `run_case()`, `wait_cases()`, and signal-trap plumbing. Runtime is already fast (`2.33s` total via `bin/test-release`), so consolidation (e.g., sourcing a small helper under `bin/`) is an optional maintainability cleanup if single-file standalone execution is not required.

7. **Redundant `state.DisableSyncForTesting()` call in `internal/cli/task_session_test.go:22`** (`TestPrepareSessionCreatesDurableHeaderAtomically`)
   - **Rationale**: `internal/cli/command_fixture_test.go:25` (`TestMain`) already enables `state.DisableSyncForTesting()`, and `internal/state/state_test.go:764` tests it directly.
   - **Recommended fix**: Remove the redundant call at `internal/cli/task_session_test.go:22`.

### Informational Observation (Unreproduced)

- During the first full-suite run (`go test -count=1 -json ./...`), `internal/cli` stalled with 16 parallel leaf tests active until hitting the 180s timeout, whereas 5 subsequent runs (including `go test -count=3 ./internal/cli` and full `./...`) passed cleanly in `11.6s-19.5s`. No goroutine dump was captured and the stall did not reproduce; noted for awareness if CI or local runs ever hit a timeout in `internal/cli`.

## Closed (2026-12-04T13:01:04Z)

Reviewed and split approved findings into focused tasks:

- `TASKS-300`: Speed up internal/cli listing and cleanup test setup with seedTaskTexts (Finding 1 non-watch files and Finding 7 redundant `DisableSyncForTesting`)
- `TASKS-301`: Parallelize config cache tests in internal/git by removing redundant env clears (Finding 2 Part A: `TestConfigurationEffectiveCacheInvalidation` and `TestConfigurationEffectiveReuseFreshnessAndRecords`)
- `TASKS-302`: Consolidate duplicated fixture, PTY, and FIFO test helpers in cmd/tasks (Finding 3)
- `TASKS-303`: Streamline watch status test harnesses and setup in internal/cli (Finding 1 watch tests and Finding 4)
- `TASKS-304`: Speed up wide-store working-topics test setup in internal/store (Finding 5)

Deferred / rejected:

- **Finding 2 Part B (new package-internal env-lookup seam in `internal/git` to parallelize the remaining 58 `t.Setenv` tests)**: Deferred. Threading a custom env-lookup seam through security-critical repository-open and config-admission paths adds permanent production/test plumbing for a package (`5.53s`) that is already well off the `go test ./...` critical path (`internal/cli` at `11.64s`).
- **Finding 6 (extract shared bash helper for the 3 `bin/test-*-release*` scripts)**: Rejected. `bin/test-release` already completes in `2.33s`, and introducing a sourced library breaks single-file script self-containment for ~40 lines of boilerplate across 3 release test scripts.
- **Informational observation (unreproduced 180s stall in `internal/cli`)**: Deferred as non-actionable without a goroutine dump or reproduction (5 subsequent runs passed in `11.6s-19.5s`).
