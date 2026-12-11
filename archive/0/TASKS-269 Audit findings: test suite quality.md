# TASKS-269: Audit findings: test suite quality

Status: closed

## Description

Read-only audit of the test suite (`*_test.go`, `internal/testutil/`, `internal/gittest/`, `bin/test*`) at `HEAD` `c78959ad9f2dc4fa155d2fad93387409386cb9bb`, verified against `docs/adrs/0011-test-suite-architecture-and-isolation.md` and `docs/adrs/0005-minimize-dependency-footprint.md`.

## Measured Baseline (Contention-Free Solo Runs)

- `go test -count=1 ./...`: 2,756 tests executed, 0 failures, 7 expected environment/opt-in skips (5 `TASK_CRYPTO_ORACLE=1` subtests in `internal/adapters/signing`, 1 `TASKTOOL_GIT_ORACLE=1` test in `internal/git`, 1 nested Darwin Seatbelt skip in `cmd/tasks`).
- Slowest Go packages (solo `go test -count=1 -json`): `internal/cli` 16.11s (`seq=0.27s` across 2 tests, `par=107.04s` across 221 tests), `internal/git` 8.76s (`seq=3.48s` across 64 tests, `par=26.55s` across 194 tests), `internal/store` 2.45s (`seq=0.21s` across 4 tests, `par=14.87s` across 104 tests), `cmd/tasks` 0.97s (all 5 tests parallel).
- Release test scripts (solo): `bin/test-release-tag` 13.54s, `bin/test-release-notes` 6.50s, `bin/test-publish-release` 4.96s (`bin/test-release` runs the three in parallel, so wall time is bounded by `bin/test-release-tag`).

- High impact: 4
- Medium impact: 2

## High Impact

### 1. Release test scripts execute independent cases serially (`bin/test-release-tag`, `bin/test-release-notes`, `bin/test-publish-release`)

- **Locations**: `bin/test-release-tag:91-141`, `bin/test-release-notes:12-24`, `bin/test-publish-release:110-135`.
- **Rationale**: `bin/test-release` parallelizes the three scripts, leaving `bin/test-release-tag` (13.54s solo) as the critical path. Measured GPG key generation in `bin/test-release-tag` takes only 1.16s; the remaining ~12s is spent running `bin/check-release-tag` 19 times sequentially (each invocation creates a fresh `GNUPGHOME`, imports `RELEASE_GPG_PUBLIC_KEYS`, runs `git verify-tag`, invokes mock `gh`, and runs `render-release-notes`), including the 6-iteration `CI_RUNS` loop at `bin/test-release-tag:131-136`. Similarly, `bin/test-release-notes` (6.50s solo) runs `check-changelog` (~166ms/call measured) 24 times and `render-release-notes` (~45ms/call measured) 20 times sequentially against shared `$work/CHANGES.md` and `$work/log`, and `bin/test-publish-release` (4.96s solo) runs 15 sequential `reject` cases overwriting `$work/log` and `$MOCK_LOG`, 9 of which share read-only `$work/assets`.
- **Recommended fix**: Run independent cases concurrently in background subshells using per-case temp files under `$work` and the same `pids`/`logs`/`wait` pattern already used in `bin/test-release`. In `bin/test-release-tag`, keep the repository read-only after setup by running the single `v1.0.5` detached-checkout case either after the parallel batch or in its own detached worktree. This requires zero new dependencies and preserves every assertion while cutting `bin/test-release` wall time by roughly 3-4x.

### 2. Sequential tests account for 40% of `internal/git` wall time (3.48s of 8.76s solo)

- **Locations (immediate zero-production-change parallelization)**: `internal/git/detached_worktree_test.go:192` (`TestDetachedWorktreePreservesCollisions`), `internal/git/detached_worktree_test.go:245` (`TestAddDetachedWorktreeWithCommitter`), `internal/git/inspect_checkout_test.go:499` (`TestInspectCheckoutEnforcesFormatAndSymlinkSafety`), `internal/git/config_include_policy_test.go:860` (`TestConfigurationParseRejectsNULBytes`).
- **Locations (structural env-seam parallelization)**: `internal/git/config_environment.go:421-472` (`prepareEnvironmentConfigurationWithPreOpen`) and ~45 sequential tests calling `injectConfiguration` or `t.Setenv("GIT_CONFIG_PARAMETERS", ...)` across `internal/git/config_command_condition_test.go`, `config_environment_test.go`, `config_include_policy_test.go`, `config_hasconfig_test.go`, `config_ownership_policy_test.go`, `config_parse_cache_test.go`, `config_cache_optimization_test.go`, `discovery_policy_test.go`, `inspect_checkout_test.go`, `worktree_config_test.go`, and `rerere_noninterference_test.go`.
- **Rationale**: Four sequential tests in `internal/git` do not need to be sequential at all or serialize large isolated subtest suites behind 1-2 global-state subtests: `TestDetachedWorktreePreservesCollisions` calls `detachedActors(t)` (`t.Setenv` x6) in all 4 subtests even though `AddDetachedWorktreeWithCommitter` (`internal/git/detached_worktree.go:31`) uses its explicit `committer Signature` (`testSignature`) and never reads `GIT_AUTHOR_*`/`GIT_COMMITTER_*`; `TestAddDetachedWorktreeWithCommitter` only calls `clearSignatureEnvironment(t)`, which duplicates `testutil.RunWithIsolatedHome` already executed in `internal/git/main_test.go`; `TestInspectCheckoutEnforcesFormatAndSymlinkSafety` (0.26s solo) runs 9 fully isolated format/symlink subtests sequentially behind `post-open-gitdir-mismatch` (line 688) and `disallowed-environment-override` (line 727); and `TestConfigurationParseRejectsNULBytes` runs 8 isolated `local-config/*` (line 972), `local-include/*`, and `post-open-refresh` subtests sequentially behind sibling `direct-parsers` and `command-include/*` (line 1013) subtests. Beyond those four, ~45 other sequential tests exist solely because `prepareEnvironmentConfigurationWithPreOpen` reads `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_i`, `GIT_CONFIG_VALUE_i`, and `GIT_CONFIG_PARAMETERS` directly via `os.Getenv`/`os.LookupEnv` in pure Go (libgit2 does not read them).
- **Recommended fix**: First, remove the dead `detachedActors(t)` and redundant `clearSignatureEnvironment(t)` calls in `detached_worktree_test.go` and split the 2 global-state subtests out of `TestInspectCheckoutEnforcesFormatAndSymlinkSafety` and `TestConfigurationParseRejectsNULBytes` so the isolated subtests call `t.Parallel()`. Second, mirror ADR-0011's `cli.IO.Env` seam with an unexported env-lookup parameter (`lookupEnv func(string) (string, bool)`, defaulting to `os.LookupEnv` when nil) on `prepareEnvironmentConfigurationWithPreOpen` and internal open/init test helpers so the ~45 `GIT_CONFIG_*` tests can run in parallel while keeping a small sequential subset exercising real `os.LookupEnv` (and keeping C `git_signature_default_from_env` tests in `signatures_test.go` sequential).

### 3. Unbatched single-file `commitTaskText` calls multiply store transactions in `internal/cli` fixtures

- **Locations**: `internal/cli/command_fixture_test.go:143` (`commitTaskText`), `internal/cli/command_query_test.go:26-28,177-178,204-218` (`TestQueryPreservesCommandFilters`, `TestQueryArchivePreviewMatchesList`, `TestQueryArchivePreviewAndApply`), `internal/cli/command_search_test.go:16-26` (`TestSearchTitleSubstringsAndFilters`), `internal/cli/command_show_test.go:71` (`TestShowLatestTask`).
- **Rationale**: `commitTaskText` opens a full `store.Begin` session (lock acquisition, tasks worktree open, commit, checkout update, close) per single file. `TestQueryArchivePreviewAndApply` runs 11 parallel subtests that each execute `run(t, root, "init")`, 3 separate `commitTaskText` calls, and `run(t, root, "archive", "3")` (44 store commits for fixture setup in one test). `TestSearchTitleSubstringsAndFilters` runs 8 sequential `commitTaskText` sessions to seed 8 tasks, and `TestQueryPreservesCommandFilters` / `TestShowLatestTask` each run 3 sequential sessions.
- **Recommended fix**: Add a batched `commitTaskTexts(t, repo, files map[string]string)` helper in `internal/cli/command_fixture_test.go` backed by a single `store.Begin` + `session.CommitFiles` transaction (and allow seeding archived paths such as `archive/0/...` directly in the initial commit when archiving itself is not the behavior under test).

### 4. Redundant full resume-and-merge lifecycles in `TestRunKeepsWorkOnFailureOrInterruption`

- **Locations**: `internal/cli/workflow_test.go:274-335` (`TestRunKeepsWorkOnFailureOrInterruption`).
- **Rationale**: `internal/cli/workflow_test.go` is the most expensive Go test file (21.63s CPU across 14 tests in solo `internal/cli`). `TestRunKeepsWorkOnFailureOrInterruption` runs 5 parallel subtests (`dirty`, `nonzero`, `interrupt`, `question`, `pi-error`), each executing two full `run` + worktree + merge lifecycles (10 full cycles). Once the first failing run transitions the task to `blocked`, the four committed-failure modes (`nonzero`, `interrupt`, `question`, `pi-error`) leave identical on-disk state (clean worktree with committed `partial` and saved session), so running the second resume-and-merge cycle on all four exercises the exact same continuation path 3 extra times.
- **Recommended fix**: Keep the first-run failure-retention assertions across all 5 modes, and run the second resume-and-merge continuation cycle on the two distinct post-failure states (`dirty` uncommitted worktree and one committed failure mode such as `nonzero`).

## Medium Impact

### 5. Isolated startup subtests serialized behind global `commands` map mutation in `internal/cli/command_store_test.go`

- **Locations**: `internal/cli/command_store_test.go:416-588` (`TestOpenCLIStartupPropagatesPathsAndVerifiedHistory`, specifically lines 474-588).
- **Rationale**: This test accounts for 0.26s of the 0.27s total sequential time in `internal/cli`. Only its first two subtests (`non-init-sets-paths-and-local-history-verified` and `init-sets-paths-without-marking-history-verified`) mutate the package-global `commands` map; the remaining three subtests (`helpers-skip-repo-calls-when-propagated-and-fallback-otherwise`, `withTasks-direct-call-checks-missing-history`, and `bare-and-missing-history-and-corrupt-head-behavior-unchanged`, which create 4 separate Git repositories) do not touch `commands`.
- **Recommended fix**: Split the three isolated subtests into a parallel test function so only the two `commands`-mutating subtests run sequentially.

### 6. Consolidate duplicated helpers with existing `internal/testutil` and `internal/gittest` primitives

- **Locations**: `internal/git/config_include_policy_test.go:15` (`writeCommandInclude`, called 207 times across 9 `internal/git` files), `internal/git/inspect_checkout_test.go:330` (`withFakeUnowned` vs `withUnownedPaths` at `internal/git/repository_format_safety_test.go:28`), `internal/config/config_test.go:866-877` (manual `os.Geteuid() == 0` + `os.Chmod(cfgPath, 0000)` vs `testutil.RequireUnreadableFile`), `internal/cli/command_fixture_test.go:87` and `internal/cli/command_store_test.go:108,524` (hardcoded local-timezone `time.Unix(1700000000, 0)` signatures vs `gittest.Signature`), and `internal/git/merge_test.go:454` (`assertExactDiskPath` vs `testutil.HasLiteralEntry`).
- **Rationale**: These local helpers duplicate already-extracted `internal/testutil` and `internal/gittest` utilities in the same packages. In particular, `internal/config/config_test.go:868` only checks `os.Geteuid() == 0` instead of probing readability like `testutil.RequireUnreadableFile` (`internal/testutil/fs.go:138`), which also handles non-root `CAP_DAC_OVERRIDE` environments; `internal/cli/command_fixture_test.go:87` uses host-local timezone via `time.Unix(1700000000, 0)` rather than `gittest.Signature`'s deterministic `.UTC()`; and `internal/git` mixes `writeCommandInclude` and `testutil.WriteFile` in the same test functions (e.g., `repository_format_safety_test.go:634-650`).
- **Recommended fix**: Replace `internal/config/config_test.go:866-877` with `testutil.RequireUnreadableFile(t, cfgPath)`, reuse `gittest.Signature` in `internal/cli/command_fixture_test.go:87` and `command_store_test.go:108,524`, delegate `assertExactDiskPath`'s per-component check to `testutil.HasLiteralEntry`, consolidate `withFakeUnowned` with `withUnownedPaths`, and replace `writeCommandInclude` calls with `testutil.WriteFile` (or keep a single thin string wrapper only if clearly named) to keep fixture conventions uniform.

## Verified Strengths and ADR-0011 Alignment

- Tiering and `cmd/tasks` scope: `cmd/tasks` (0.97s solo, 5 parallel tests) is cleanly scoped to process-boundary behavior (version, signal forwarding, OS execution denial, closed-pipe SIGPIPE) without duplicating internal matrix coverage.
- Environment isolation and durability: `testutil.RunWithIsolatedHome` is wired into `TestMain` across all 7 Git/HOME-touching packages (`cmd/tasks`, `internal/git`, `internal/store`, `internal/cli`, `internal/adapters/signing`, `internal/gittest`, `internal/testutil`), while `internal/config` tests pass explicit `xdg`/`home` arguments to `Load`. `state.DisableSyncForTesting()` is enabled in `internal/cli` and `internal/store` `TestMain` while real fsyncs stay active in `internal/state` and `cmd/tasks`.
- Sleep hygiene and Git CLI usage: All 3 `time.Sleep` occurrences (`internal/process/process_test.go:30`, `internal/cli/render_process_test.go:46`, `internal/cli/editor_test.go:149`) are blocking child-helper waits or bounded polls rather than flaky coordination sleeps, and `testutil.RunGit`/`TryGit` usage outside `internal/gittest/gittest_test.go` is limited to a handful of genuine CLI interop/oracle checks.

## Closed (2026-12-03T14:51:07Z)

Split approved test-suite improvements into focused tasks:

- `TASKS-276`: Parallelize independent test cases in release test scripts (Finding 1)
- `TASKS-277`: Speed up internal/cli tests by batching fixture commits, trimming redundant resume cycles, and parallelizing startup subtests (Findings 3, 4, 5, and the `internal/cli` `gittest.Signature` portion of Finding 6)
- `TASKS-278`: Parallelize isolated internal/git tests and consolidate duplicated test helpers (Finding 2 zero-production-change parallelization and the `internal/git` and `internal/config` portions of Finding 6)

Intentionally deferred:

- Structural `lookupEnv` test seam in `internal/git/config_environment.go` (`prepareEnvironmentConfigurationWithPreOpen`) and `internal/git/native.go` for ~45 sequential `GIT_CONFIG_*` tests (Finding 2, part 2): `internal/git` (8.76s solo) is already well off the critical path of `go test ./...` (dominated by `internal/cli` at 16.11s), so adding a permanent env-injection seam in production open/init paths and rewriting ~45 tests adds maintenance surface without reducing end-to-end `bin/test` wall time.
- Replacing 207 `writeCommandInclude` call sites across 9 `internal/git/*_test.go` files with `testutil.WriteFile` (Finding 6, `writeCommandInclude` sub-item): `writeCommandInclude` is a 6-line string-accepting wrapper whereas `testutil.WriteFile` takes `[]byte`, so rewriting 207 call sites across 9 files to add `[]byte(...)` casts is high-churn cosmetic diff with negligible benefit.
