# TASKS-230: Audit findings: test suite quality

Status: closed

## Description

Read-only audit of the test suite across all 13 packages (108 test/test-support files, 52,016 lines, 2,461 test/subtest executions) at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`.

Verified against `docs/adrs/0011-test-suite-architecture-and-isolation.md` and `docs/adrs/0005-minimize-dependency-footprint.md`. Overall the suite is well-aligned with ADR-0011 (sleep discipline, durability gating, conservative parallelism, `cmd/tasks` scope, and ownership/safe.directory isolation are all healthy). Uncontended `go test -count=1` baseline on macOS arm64 (`go1.27.4`): 18.18s full suite (`internal/cli` 11.02s, `internal/git` 6.18s, `internal/store` 1.98s, `internal/state` 0.55s, `internal/adapters/signing` 0.48s, `internal/tail` 0.41s; note `cmd/tasks` failed only on `TestNativeLifecycleWithOSExecutionDenied` because the audit ran inside a nested sandbox).

- High impact: 2
- Medium impact: 4
- Low impact: 1

## High Impact

### 1. Ambient Git environment variables leak through `RunWithIsolatedHome` and `RunWithGlobalGitConfig`

- **Locations**: `internal/testutil/home.go:19-40` (`RunWithIsolatedHome`), `internal/testutil/home.go:57-93` (`RunWithGlobalGitConfig`), production consumers in `internal/git/environment.go:11-28` (`validateEnvironment`) and `internal/git/config_environment.go:432-488`.
- **Rationale**: ADR-0011 requires strict host environment and Git configuration isolation in `TestMain` and subprocess fixtures. `RunWithIsolatedHome` only sets `HOME`, `XDG_CONFIG_HOME`, and `TASKS_TEST_HOME_ISOLATED=1`; it does not clear ambient Git config, discovery, or identity variables. `RunWithGlobalGitConfig` strips `GIT_CONFIG_KEY_*`/`GIT_CONFIG_VALUE_*` and resets `GIT_CONFIG_COUNT`/`GIT_CONFIG_PARAMETERS`, but still inherits `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`, `GIT_DIR`, etc. Reproduced live against `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`: `GIT_CONFIG_PARAMETERS="unclosed"` fails `TestCreateNumbersSharedAcrossWorktrees` in `./internal/cli`, `GIT_CONFIG_PARAMETERS='"user.name"="AmbientLeak"'` fails `TestCommitSelectedFilesPreservesOtherContentAndStaging` in `./internal/store`, `GIT_AUTHOR_NAME="Ambient Host Author"` fails `TestTopicMergeResolvesSignaturesInDestinationContext` in `./internal/cli`, `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=badkey GIT_CONFIG_VALUE_0=x` and `GIT_DIR=/tmp/nonexistent-git-dir` both fail `TestPeelCommit` in `./internal/git`, and `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_SYSTEM` pointing at a nonexistent path fail `TestCommondirEscapeToForeignOwnedDirectoryRejected` inside `RunWithGlobalGitConfig`.
- **Recommended fix**: Add a single shared sanitization list in `internal/testutil/home.go` and apply it in both `RunWithIsolatedHome` (via `os.Unsetenv` before calling `run()`) and `RunWithGlobalGitConfig` (via `EnvWithOverrides` / `dropEnvPrefixes`) covering `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG`, `GIT_CONFIG_COUNT`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_KEY_*`, `GIT_CONFIG_VALUE_*`, `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE`, `GIT_NAMESPACE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_CEILING_DIRECTORIES`, `GIT_DISCOVERY_ACROSS_FILESYSTEM`, and `GIT_AUTHOR_*`/`GIT_COMMITTER_*`. Add regression checks in `internal/testutil/home_test.go`.

### 2. `TestCleanupMergeAttrTreeDepthCap/default-depth-cap-fails-closed` accounts for 28% of `internal/git` solo wall time by writing 2,050 loose objects

- **Locations**: `internal/git/merge_preflight_quarantine_test.go:835-852` (`writeNestedTree`), `internal/git/merge_preflight_quarantine_test.go:854-982` (`TestCleanupMergeAttrTreeDepthCap`, subtest `default-depth-cap-fails-closed` at lines 959-981), `internal/git/merge_preflight_pack_test.go:21-134` (`mergePreflightPack`), `internal/git/merge_integration.go:69,297-306` (`TASK_MAX_MERGE_ATTR_TREE_DEPTH = 2048`, `BranchMergeWouldKeepTree`, `mergeWouldKeepTreeWithMaxDepth`).
- **Rationale**: `default-depth-cap-fails-closed` calls `writeNestedTree(t, repo, 2049, "updated\n")`, performing 2,050 `repo.WriteTree` cgo calls that create 2,050 separate loose object files on disk, followed by 2,050 `unlinkat` syscalls during `t.TempDir()` cleanup. Measured solo timings: full `./internal/git` takes 6.138s, while skipping only `TestCleanupMergeAttrTreeDepthCap/default-depth-cap-fails-closed` drops `./internal/git` to 4.427s (-1.71s / -28%). Alone, `default-depth-cap-fails-closed` takes 1.68s (2.018s pkg elapsed; 2.32s inside solo `./internal/git`; 8.27s under full-suite load), whereas the other three subtests (`exact-boundary`, `unchanged-deep-subtree-pruned`, `grows-heap-stack-and-detects-deep-attr`) complete together in 0.10s. CPU profiling confirms `TestCleanupMergeAttrTreeDepthCap.func4` consumes 1.94s CPU (`writeNestedTree` 1.81s) plus loose-object cleanup inside `os.RemoveAll`.
- **Recommended fix**: Build the 2,049 nested 33-byte tree objects in memory and write them into a single packfile + v2 index by extracting an in-memory object slice helper from the existing `mergePreflightPack` in `internal/git/merge_preflight_pack_test.go` (zero new dependencies). That preserves end-to-end verification of `BranchMergeWouldKeepTree` hitting the real 2,048 depth cap and C heap-stack growth while reducing 2,050 cgo/file-create/unlink cycles to one packfile and one index file. Alternatively, because `BranchMergeWouldKeepTree` is a two-line wrapper around `mergeWouldKeepTreeWithMaxDepth(..., maxCleanupMergeAttrTreeDepth)` and `exact-boundary` + `grows-heap-stack-and-detects-deep-attr` already verify boundary enforcement and stack growth, assert `maxCleanupMergeAttrTreeDepth == 2048` and drop the 2,050-object loose write.

## Medium Impact

### 3. `internal/testutil` lacks `TestMain` home isolation, leaving `TestRunGitAndTryGit` coupled to host `~/.gitconfig`

- **Locations**: `internal/testutil/git_test.go:11-21` (`TestRunGitAndTryGit`), `internal/testutil/home.go:19-40` (`RunWithIsolatedHome`).
- **Rationale**: Every other package that runs Git or libgit2 (`cmd/tasks`, `internal/adapters/signing`, `internal/cli`, `internal/git`, `internal/gittest`, `internal/store`) defines `TestMain` calling `testutil.RunWithIsolatedHome(m.Run)` per ADR-0011. `internal/testutil` itself omits `TestMain`, yet `TestRunGitAndTryGit` invokes `RunGit(t, dir, "init", "-b", "main")`. Reproduced live: running `HOME=<dir-with-malformed-.gitconfig> go test -count=1 ./internal/testutil` fails `TestRunGitAndTryGit` with `fatal: bad config line 1`.
- **Recommended fix**: Add `func TestMain(m *testing.M) { os.Exit(RunWithIsolatedHome(m.Run)) }` in `internal/testutil/home_test.go` (or `internal/testutil/main_test.go`).

### 4. Avoidable per-test fixture overhead in `internal/cli` (`initFixtureRepo` and `taskWorkflowFixtureWith`)

- **Locations**: `internal/cli/command_fixture_test.go:35-54` (`initFixtureRepo`), `internal/cli/command_fixture_test.go:64-124` (`commitTasksConfig`), `internal/cli/workflow_test.go:38-65` (`taskWorkflowFixtureWith`), `internal/gittest/gittest.go:71-92` (`SeedLocalTasks`).
- **Rationale**: `internal/cli` is the slowest solo package (11.02s wall, 68.90s sampled CPU). CPU profiling (`go tool pprof` on `go test -count=1 ./internal/cli`) shows `initFixtureRepo` consumes 7.71s CPU (11.2% of the package), of which 1.66s (21.5% of `initFixtureRepo` and 92.7% of all `SetLocalConfig` time in `internal/cli`) is spent calling `repo.SetLocalConfig` three separate times per fixture (`user.name`, `user.email`, `commit.gpgsign`), each doing a full libgit2 config load, lockfile write, and rename. In addition, `taskWorkflowFixtureWith` calls `commitTasksConfig(t, repo, config)` (0.76s CPU) on a fresh repository with no `refs/heads/tasks` branch (performing unnecessary `ResolveCommit`, `Paths`, `EvalSymlinks`, and `os.Stat` calls) even though `gittest.SeedLocalTasks(t, repo, config)` already accepts non-empty config strings. `taskWorkflowFixtureWith` also allocates an extra `t.TempDir()` and writes an identical `#!/bin/sh\nexit 99\n` `pi` stub script per test even though `workflowFixture.invokePi` injects `IO.Runner` and only needs a read-only executable on `PATH` for `exec.LookPath`.
- **Recommended fix**: In `initFixtureRepo`, append the three config entries to `.git/config` in a single file append instead of three sequential `repo.SetLocalConfig` calls. In `taskWorkflowFixtureWith`, replace the `if config != "" { commitTasksConfig(...) } else { gittest.SeedLocalTasks(t, repo, "") }` branch with `gittest.SeedLocalTasks(t, repo, config)`, and create the immutable `pi` stub directory once via `sync.Once` (or `TestMain`) instead of per test.

### 5. Byte-for-byte duplicate loose annotated-tag object writer across `internal/git` and `internal/store`

- **Locations**: `internal/git/inspect_test.go:80-100` (`writeLooseTag`), `internal/store/native_history_test.go:195-215` (`writeLooseTagObject`), `internal/testutil/git.go`.
- **Rationale**: `writeLooseTag` and `writeLooseTagObject` are line-for-line identical (identical tag header, tagger identity, SHA-1 computation, zlib compression, and fanout object write). Both `internal/git` and `internal/store` already import `internal/testutil` (whereas `internal/git` cannot import `internal/gittest`), matching how `testutil.WriteGitIndex` is shared.
- **Recommended fix**: Move the helper into `internal/testutil/git.go` as `WriteLooseTag(t testing.TB, commonDir string, target [20]byte, targetType, name string) [20]byte` (with a unit check in `internal/testutil/git_test.go`) and replace both package-local copies.

### 6. Duplicated loose/symbolic ref writers and unreadable-directory (`chmod 0`) boilerplate across packages

- **Locations**: Loose/symbolic ref writers (5 sites): `internal/cli/git_fixture_test.go:94-110` (`writeFixtureLooseRef`, `writeFixtureSymbolicRef`), `internal/git/inspect_test.go:300-308,475-483`, `internal/store/native_history_test.go:253-260`, `internal/store/local_fixture_test.go:70-80`. Unreadable-directory setup + capability probe (12 sites + 1 site missing probe): `internal/cli/command_listing_test.go:436-447,553-565`, `internal/git/encoding_test.go:463-468`, `internal/git/inspect_test.go:1609-1615,1641-1647,1909-1915,2024-2030,2361-2367,2692-2700`, `internal/store/commit_test.go:512-518`, `internal/store/topics_test.go:445-451,554-560`, and `internal/store/task_test.go:1310-1315` (`TestCheckCleanBatchParityAndIsolation`, which chmods `storageHidden` to `0` without the `os.ReadDir` probe).
- **Rationale**: Both patterns are repeated identically across `internal/git`, `internal/store`, and `internal/cli`, all of which already import `internal/testutil`. Consolidating them removes repetitive `MkdirAll`/`WriteFile`/`Chmod`/`Cleanup`/`Skip` boilerplate and ensures cleanup restoration and root-capability skips are applied uniformly.
- **Recommended fix**: Add `WriteLooseRef(t testing.TB, commonDir, name, content string)` to `internal/testutil/git.go` and `RequireUnreadableDir(t testing.TB, dirs ...string)` to `internal/testutil/fs.go`, then replace the duplicated closures and chmod blocks across the three packages (keeping `writeFixtureLooseRef`/`writeFixtureSymbolicRef` as thin `internal/cli` wrappers if desired for readability).

## Low Impact

### 7. Routine `git pack-refs --all` subprocesses used for fixture setup where in-process `packed-refs` writes suffice

- **Locations**: `internal/cli/cleanup_branches_test.go:29` (`TestCleanupBranchesDefaultsToLocalMainWithoutTaskRecords`), `internal/store/watch_cache_test.go:91` (`TestInspectorRefWitnessCacheAndInvalidation`).
- **Rationale**: ADR-0011 reserves `testutil.RunGit` for genuine Git CLI interoperability fixtures and verification oracles. Elsewhere in the suite (`internal/cli/topic_test.go:674`, `internal/git/native_test.go:472`, `internal/git/inspect_test.go:337,495`), `packed-refs` fixtures are written directly in-process. Neither `cleanup_branches_test.go:29` nor `watch_cache_test.go:91` tests Git CLI `pack-refs` interoperability; both only need refs stored in `packed-refs` with loose copies removed.
- **Recommended fix**: Add a small `gittest.PackRefs(t testing.TB, repo *git.Repository)` helper in `internal/gittest/gittest.go` that reads direct refs under `refs/heads/` and `refs/remotes/`, writes sorted entries to `packed-refs`, and removes the loose ref files, then use it in `cleanup_branches_test.go:29` and `watch_cache_test.go:91`.

## Verified Healthy Areas (No Action Needed)

- Wall-clock sleep discipline (ADR-0011): only 3 `time.Sleep` calls across 52,016 lines of tests, all compliant.
- Durability gating (ADR-0010 / ADR-0011): `state.DisableSyncForTesting()` enabled in `internal/cli` and `internal/store` `TestMain`, real fsyncs active in `internal/state` and `cmd/tasks`.
- Parallelism and global-state discipline: all sequential top-level tests genuinely mutate process-global state or measure allocations.
- `cmd/tasks` scope: 4 focused process-boundary tests (298 lines) with no redundant matrix duplication.
- Ownership / `safe.directory` test isolation: all `withUnownedPaths` tests run under `RunWithGlobalGitConfig` with explicit `[safe] directory =` resets.

## Closed (2026-12-02T16:03:07Z)

Split all 7 findings from this test suite audit into focused implementation tasks:

- `TASKS-253`: Sanitize ambient Git env vars in testutil isolation helpers and add TestMain to internal/testutil (findings #1 and #3)
- `TASKS-254`: Build 2,049 nested trees in an in-memory packfile in TestCleanupMergeAttrTreeDepthCap (finding #2)
- `TASKS-255`: Reduce per-test fixture setup overhead in internal/cli initFixtureRepo and taskWorkflowFixtureWith (finding #4)
- `TASKS-256`: Consolidate duplicated WriteLooseTag, WriteLooseRef, and RequireUnreadableDir test helpers into internal/testutil (findings #5 and #6)
- `TASKS-257`: Add gittest.PackRefs to replace routine git pack-refs subprocesses in tests (finding #7)

No findings were rejected or deferred.
