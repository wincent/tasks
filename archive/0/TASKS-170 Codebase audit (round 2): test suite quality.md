# TASKS-170: Codebase audit (round 2): test suite quality

Status: closed

## Description

Read-only test suite quality audit of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d` (started from `f28492b94c5299685c3a235d61279297cedba175`; all findings apply to both revisions) across all `*_test.go` files, `internal/testutil/`, `bin/test*`, and CI scripts, reviewed against `docs/adrs/0011-test-suite-architecture-and-isolation.md`. Contains 8 concrete, verified findings (2 High, 4 Medium, 2 Low) for review and splitting into subtasks.

### Measured Test Timing Baseline

- Full suite (`go test -count=1 ./...`): 17.0s wall time across 12 packages (552 top-level tests, 1,397 subtests). Under parallel package load: `internal/git` 14.37s, `internal/cli` 12.11s, `internal/store` 10.43s, `cmd/tasks` 2.16s, all other packages <0.5s.
- Uncontended per-package runs:
  - `./internal/cli`: 9.46s-10.03s (`sum_top` 72.95s-79.65s, `seq_sum` 0.07s across 197 top-level tests; ~8x parallelism).
  - `./internal/git`: 5.30s-5.34s (`sum_top` 10.50s-11.53s, `seq_sum` 2.84s across 202 top-level tests; 53% of wall time in sequential tests).
  - `./internal/store`: 2.83s-2.86s (`sum_top` 10.07s-10.25s, `seq_sum` 0.27s across 86 top-level tests; `TestTaskHistoryLastUpdatesParity/wide_multi-bucket_history` alone takes 1.33s uncontended / 7.37s under full-suite load).
  - `./cmd/tasks`: 0.99s (`sum_top` 0.62s across 4 top-level tests; 0 `t.Parallel()` calls).

### High Impact

#### 1. Replace oversized 1,200-ticket fixture in `TestTaskHistoryLastUpdatesParity/wide_multi-bucket_history`

- Locations: `internal/store/history_test.go:513-517` (`TestTaskHistoryLastUpdatesParity`), calling `wideTaskHistory` at `internal/store/history_test.go:254-292`
- Rationale: `TestTaskHistoryLastUpdatesParity/wide_multi-bucket_history` took 1.18s completely isolated, 1.33s out of 2.86s (47% of wall time) in an uncontended `internal/store` run, and 7.10s-7.37s out of 9.18s-10.43s (~71% of `internal/store` wall time) during a full `./...` run. Right above it, `TestTaskHistoryScale` (`internal/store/history_test.go:318-377`) was already compacted to 18 tickets across two archive buckets (`archive/0`, `archive/1000`) plus root and 12 commits, running in 0.06s (20x faster), while full-scale batched runs are already covered by `BenchmarkTaskHistoryScaleBatched` (`internal/store/history_test.go:409-416`). `TaskHistory.LastUpdates` (`internal/store/history.go:200-350`) has no scale threshold beyond `historyDeltaLimit = 128`, already exercised by `dense_fallback_and_archive_moves` (`history_test.go:473-511`, 0.06s). Moreover, `wideTaskHistory(t, 1200, 40)` only populates a single archive bucket (`archive/0` for tickets 1..999) plus root, so it does not actually test multi-bucket archives despite its name.
- Recommended fix: Share the compact two-archive-bucket (`archive/0`, `archive/1000`) plus root fixture from `TestTaskHistoryScale` in `TestTaskHistoryLastUpdatesParity/wide_multi-bucket_history`, checking `LastUpdates` parity against `LastUpdate` (or expected tips) across all three directories, and keep `wideTaskHistory` exclusively for benchmarks.

#### 2. Parallelize `testutil.RunWithGlobalGitConfig` in the parent process across all 10 subprocess-isolated callers

- Locations: `internal/testutil/home.go:51-92` (`RunWithGlobalGitConfig`), and callers in `internal/git/repository_format_safety_test.go:288,403,687`, `internal/git/config_hasconfig_test.go:144,200`, `internal/git/config_ownership_policy_test.go:169`, `internal/git/config_parse_cache_test.go:686`, `internal/git/config_context_test.go:168`, `internal/git/discovery_policy_test.go:140`, `internal/git/config_cache_optimization_test.go:650-652`, and `internal/store/signatures_test.go:17-23`
- Rationale: Sequential tests account for 2.84s of `internal/git`'s 5.34s uncontended wall time (53%). Nine of those sequential tests call `testutil.RunWithGlobalGitConfig` as their first statement and sum to 0.68s uncontended (~2.1s under full-suite parallel load), plus `TestMetadataRemainsUnsignedWithSigningPolicy/global` in `internal/store` (0.10s uncontended / 0.40s loaded). `TestOpenRepositorySharesPreOpenConfigurationCapture` (`internal/git/config_cache_optimization_test.go:650-652`) already runs `t.Parallel()` before `RunWithGlobalGitConfig`, confirming that the parent branch is parallel-safe because it only writes a temp dir and executes an isolated child subprocess without mutating parent env or package globals. Five other callers cannot place `t.Parallel()` unconditionally at the top of the test because their child body calls `t.Setenv`/`injectConfiguration`, which panics after `t.Parallel()`.
- Recommended fix: Call `t.Parallel()` inside the parent branch of `testutil.RunWithGlobalGitConfig` (after confirming `os.Getenv(globalConfigChildEnv) != t.Name()`), remove the caller-side `t.Parallel()` at `internal/git/config_cache_optimization_test.go:651` to avoid double-calling `t.Parallel()`, and document that callers must invoke `RunWithGlobalGitConfig` before any non-parallel setup.

### Medium Impact

#### 3. Trim 6 redundant full-workflow PTY subtests in `internal/cli/program_status_test.go`

- Locations: `internal/cli/program_status_test.go:25-28` (`TestProgramStatusRunAndGoSuccess`), `internal/cli/program_status_test.go:65-194` (`TestProgramStatusFailuresEmitError`), `internal/cli/program_status_test.go:268-315` (`TestProgramStatusLaunchWiring`)
- Rationale: `internal/cli/program_status_test.go` consumes 8.17-9.31 CPU-seconds (~11-12% of all CPU time in `internal/cli`) across 17 full `taskWorkflowFixture` + `CapturePTY` + `Run(...)` subtests (in addition to 3 multi-task subtests in `TestRunMultipleTasksProgramStatus`). Several subtests duplicate cheaper unit tests or sibling integration subtests: `env_enable_still_respects_outside_tmux_gating` (line 295, 0.52s) duplicates `config_test.go:225-397` + `terminal/program_status_test.go:127-134`; `no_color_still_emits_program_status` (line 302, 0.53s) tests `NO_COLOR=1`, which neither `launchTaskWithOptions` nor `NewProgramStatus` inspects; `TestProgramStatusFailuresEmitError` runs four post-`Working()` error paths (0.53s-0.72s each) that all return into the single `status.Finish(ctx, err)` call; and `TestProgramStatusRunAndGoSuccess` runs three `run` success outcomes (0.53s-0.72s each) that all return `nil` into `status.Finish(ctx, nil)`.
- Recommended fix: Keep one `run` success (`run merged`), `go merged`, `post-checkout hook failure`, one post-Pi error (`pi exit non-zero`), `resumed checkout emits working and done with distinct id`, `TestProgramStatusCancellationClearsRecord`, `TestProgramStatusLaunchWiring` (`run disabled via config`, `go disabled via env`, `tasks pi does not emit`), `TestProgramStatusReadOnlyAndPreflight`, and `TestRunMultipleTasksProgramStatus`. Remove the redundant subtests (`run no-merge`, `run closed without changes`, `pi needs attention`, `merge conflict`, `go failure emits error`, `env enable still respects outside tmux gating`, and `no color still emits program status`), saving ~3.5-4.0 CPU-seconds in `internal/cli`.

#### 4. Replace routine `systemGit(..., "config", ...)` fixture setup in `internal/cli/topic_test.go` and `internal/cli/cleanup_destination_test.go`

- Locations: `internal/cli/topic_test.go:280-296` (`TestTopicMergeResolvesSignaturesInDestinationContext`), `internal/cli/cleanup_destination_test.go:534-535` (`TestCleanupUncheckedOutTopicPreflightAndWorktreeConfig`)
- Rationale: `TestTopicMergeResolvesSignaturesInDestinationContext` runs 5 parallel subtests (0.27s-0.45s each isolated, 0.98s-1.17s each during package runs, ~3.76 CPU-seconds total) and spawns 26 `git config` subprocesses (`topic_test.go:280-283, 292-295`) plus 3 `git log` subprocesses. `cleanup_destination_test.go:534-535` spawns 4 more `git config --worktree` subprocesses across 2 subtests. Unlike `topic_test.go:229` (which tests a worktree config written by `git config --worktree`), these 30 calls are routine fixture setup writing INI keys into `<gitdir>/config.worktree` or unsetting `user.name`/`user.email` from `.git/config`.
- Recommended fix: Add an in-process helper `writeFixtureWorktreeConfig(t, dir, content)` (writing `<gitdir>/config.worktree` via `writeSafetyFile`) and initialize the fixture repo without `user.name`/`user.email` (or strip those lines from `.git/config` in-process), eliminating 30 routine `git` subprocess spawns while preserving `topic_test.go:229` as the Git CLI interoperability check.

#### 5. Replace `t.Setenv` with `command.Env` in `cmd/tasks/main_test.go` and enable `t.Parallel()` across `cmd/tasks`

- Locations: `cmd/tasks/main_test.go:47-155` (`TestExecutableVersionOutsideRepository`, `TestExecutableForwardsAndPreservesSignalsAfterChildCleanup`), `cmd/tasks/pipe_test.go:16` (`TestExecutableTailClosedPipeExitsNormally`), `cmd/tasks/denial_test.go:12` (`TestNativeLifecycleWithOSExecutionDenied`)
- Rationale: `cmd/tasks` currently has zero `t.Parallel()` calls. `TestExecutableForwardsAndPreservesSignalsAfterChildCleanup` accounts for 0.46s uncontended (1.23s full-suite) out of `cmd/tasks`'s 0.62s (1.74s full-suite) total across its two sequential subtests (`SIGINT` 0.23s, `SIGTERM` 0.23s). Lines 98-101 call `t.Setenv` four times solely to configure `exec.CommandContext`, whereas every other test in `cmd/tasks` (`main_test.go:58`, `pipe_test.go:49`, `denial_test.go:29`) passes child env via `command.Env`.
- Recommended fix: Set those four variables on `command.Env` (using an exported `testutil.EnvWithOverrides` helper) and add `t.Parallel()` to all four top-level tests and both signal subtests in `cmd/tasks`, roughly halving `cmd/tasks` test execution time.

#### 6. Consolidate duplicated environment-override and Git index-staging test helpers

- Locations: `internal/testutil/home.go:94-119` (`envWithOverrides`) vs `internal/cli/command_fixture_test.go:181-205` (`withEnv`); `internal/store/local_fixture_test.go:14-47` (`editIndex`, `stageIndexFile`) vs `internal/cli/git_fixture_test.go:294-358` (`fixtureEditIndex`, `stageFixtureFiles`); and `seedMain`/`seedLocalTasks` boilerplate across `cmd/tasks/local_fixture_test.go:33-80`, `internal/cli/command_fixture_test.go:66-87`, `internal/cli/local_fixture_test.go:10-42`, and `internal/store/local_fixture_test.go:71-84`
- Rationale: `envWithOverrides` and `withEnv` implement nearly identical `[]string` environment slice mutation logic; `internal/testutil` has zero internal package dependencies, so exporting `EnvWithOverrides` lets `internal/cli` drop `withEnv` and lets `cmd/tasks/main_test.go` replace `t.Setenv`. Similarly, `editIndex`/`stageIndexFile` in `internal/store` and `fixtureEditIndex`/`stageFixtureFiles` in `internal/cli` duplicate the exact same temporary-index copy, `repo.EditIndexFile`, atomic `os.Rename`, executable-bit detection, and `WriteWorktreeBlob` staging flow (note that `internal/git` imports `internal/testutil`, so `git.Repository`-based helpers would require a separate `internal/gittest` package rather than `internal/testutil`).
- Recommended fix: Export `EnvWithOverrides` from `internal/testutil` and remove `withEnv` from `internal/cli/command_fixture_test.go`. Optionally consolidate the `git.Repository` index-staging and repo-seeding helpers into a small `internal/gittest` package if desirable.

### Low Impact

#### 7. Enable `t.Parallel()` for non-env cases in `TestNativeMergeNeverInterferesWithRerere` and `TestExternalProcessCannotPublishLockedReference`

- Locations: `internal/git/rerere_noninterference_test.go:14-49` (`TestNativeMergeNeverInterferesWithRerere`), `internal/git/native_test.go:633-679` (`TestExternalProcessCannotPublishLockedReference`)
- Rationale: `TestNativeMergeNeverInterferesWithRerere` (0.18s-0.19s uncontended / 0.62s-0.77s loaded) runs all 6 modes sequentially even though only `"injected"` (lines 41-49) calls `t.Setenv("GIT_CONFIG_PARAMETERS", ...)`; the other 5 modes only mutate their own temp repos. `TestExternalProcessCannotPublishLockedReference` (0.04s uncontended) passes env via `command.Env` without mutating parent env or package globals, yet omits `t.Parallel()`.
- Recommended fix: Separate the `"injected"` mode into a dedicated sequential test so the other 5 modes run with `t.Parallel()`, and add `t.Parallel()` to `TestExternalProcessCannotPublishLockedReference`.

#### 8. Reduce static filler file count in `TestSparseMergeWalkCaseSensitivityAndStagedChecks`

- Locations: `internal/git/sparse_transitions_test.go:202-235` (`TestSparseMergeWalkCaseSensitivityAndStagedChecks`, `setupMixed`)
- Rationale: `setupMixed` adds 40 static files (`dir/file-00.txt` .. `dir/file-39.txt`) alongside its 6 mixed-case test files in every one of its 12 subtests (`{case-sensitive, ignore-case} x 6` = 480 extra blobs/worktree files/index entries), contributing 4.43 CPU-seconds (0.34s-0.42s per subtest, also increasing hold time on `mergeDriverRegistry.Lock()`). `task_sparse_walk` (`internal/git/sparse.go:154-275`) has no entry-count threshold.
- Recommended fix: Reduce the static filler loop at `internal/git/sparse_transitions_test.go:220` from `40` to `2`-`3` files, preserving multi-entry subdirectory walk coverage while avoiding ~450 unnecessary blob writes and worktree checkouts.

## Closed (2026-12-01T15:16:34Z)

Split approved findings from this audit into focused tasks:

- TASKS-185: Use compact two-bucket fixture in TestTaskHistoryLastUpdatesParity (Finding 1)
- TASKS-186: Parallelize testutil.RunWithGlobalGitConfig in parent process and export EnvWithOverrides (Finding 2 and Finding 6 `EnvWithOverrides` consolidation)
- TASKS-187: Trim redundant full-workflow PTY subtests in program_status_test.go (Finding 3)
- TASKS-188: Replace routine git config subprocesses in topic_test.go and cleanup_destination_test.go (Finding 4)
- TASKS-189: Replace t.Setenv with command.Env and enable t.Parallel across cmd tasks tests (Finding 5)
- TASKS-190: Parallelize non-env internal git tests and trim filler files in TestSparseMergeWalkCaseSensitivityAndStagedChecks (Findings 7 and 8)

Deferred findings:

- Finding 6 (creating a new `internal/gittest` package to share ~40 lines of `git.Repository` index-staging and repo-seeding helpers across `internal/store`, `internal/cli`, and `cmd/tasks`): Deferred. Exporting `testutil.EnvWithOverrides` captures the zero-new-package consolidation, while adding a new internal package solely for small fixture wrappers adds package surface for minimal benefit.
