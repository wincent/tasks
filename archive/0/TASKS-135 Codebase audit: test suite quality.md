# TASKS-135: Codebase audit: test suite quality

Status: closed

## Description

Read-only test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5` across all `*_test.go` files, `internal/testutil/`, `bin/test*`, and `.github/workflows/ci.yml`, reviewed against `docs/adrs/0011-test-suite-architecture-and-isolation.md`. Contains 13 concrete, verified findings (4 High, 6 Medium, 3 Low) for review and splitting into subtasks.

### Measured Baseline

- Full Go suite (`go test -count=1 -json ./...`): 445 top-level tests and 1,089 subtests across 12 packages; total wall time ~14.4s (package sum 29.29s). Two tests failed only due to nested-sandbox restrictions (`cmd/tasks::TestNativeLifecycleWithOSExecutionDenied` cannot apply nested `sandbox_init`, and `internal/store::TestBootstrapMissingLocalBranchNeverContactsRemotes` panicked on `httptest.NewServer` loopback `bind: operation not permitted`).
- Isolated package wall times for the two dominant packages: `internal/cli` 10.03s-10.26s (`66.40s` CPU samples, 97.4% in `runtime.cgocall` + `syscall.rawsyscalln`; 0.903s sequential phase across 7 tests, 9.128s parallel phase across 173 tests) and `internal/git` 4.56s-4.74s (`18.15s` CPU samples; 2.595s sequential phase across 62 tests, 1.969s parallel phase across 116 tests).
- Release shell test scripts: `bin/test-publish-release` 6.07s isolated (9.85s under load), `bin/test-release-notes` 2.37s isolated (4.01s under load), `bin/test-release-tag` 9.97s under load (exited 2 due to sandboxed `gpg-agent`). Combined, these 3 scripts rival or exceed the wall time of all 1,534 Go tests.

### High Impact

#### 1. Undrained and unwaited raw `testutil.OpenPTY()` calls in `internal/cli` create a latent PTY deadlock and leak background goroutines

- Locations: `internal/cli/topic_test.go:326` (`TestPiCreatesTopicWithoutMerging`), `internal/cli/workflow_test.go:491` (`TestExistingTaskSessionAndDeletedTranscript`), `internal/cli/default_target_branch_test.go:132` (`TestDefaultTargetBranchPiAndMergeCustomMainTopic`), `internal/cli/launch_test.go:37` (`TestLaunchModelOverride`), `internal/cli/launch_test.go:114` (`TestLaunchModelAliases`), `internal/cli/launch_test.go:233` (`TestLaunchInvalidConfigOrEnvFailsBeforeMutatingState`), `internal/cli/workflow_test.go:406` (`TestPiPromptIsPerInvocation`).
- Rationale: Three tests (`topic_test.go:326`, `workflow_test.go:491`, `default_target_branch_test.go:132`) open a PTY with `testutil.OpenPTY()` and pass `slave` as `IO.Out` without ever draining `master`. On Darwin, PTY buffers are ~1 KiB, so any output exceeding the kernel buffer blocks writes indefinitely (`workflow_test.go:491` runs multiple interactive launches on the same undrained PTY, right below `workflow_test.go:409` which explicitly comments `// Keep repeated launches from filling the terminal buffer`). Four additional sites (`launch_test.go:37,114,233`, `workflow_test.go:406`) spawn unwaited `go io.Copy(io.Discard, master)` goroutines instead of using the existing synchronized `testutil.CapturePTY(t, 0)` helper (`internal/testutil/pty.go:63-112`), which drains `master` and waits for the reader goroutine in `t.Cleanup`.
- Recommended fix: Replace all 7 manual `testutil.OpenPTY()` / `ClosePTY()` / `go io.Copy` blocks with `slave, _ := testutil.CapturePTY(t, 0)` so every PTY is drained and cleaned up deterministically without leaking goroutines.

#### 2. `bin/test-publish-release` recreates identical archives and recomputes SHA-256 + `jq` JSON 20 times (~6.1s isolated, ~9.8s under load)

- Locations: `bin/test-publish-release:82-109` (`setup_assets`, invoked 20 times across lines 129-227) and `bin/test-publish-release:152-186` (changelog validation cases overlapping `bin/test-release-notes:101-162`).
- Rationale: Every call to `setup_assets` deletes and recreates the same 4 dummy archives and spawns 4 `shasum`/`sha256sum` processes plus 5 `jq` processes (~180 subprocesses across 20 test cases). Timing 20 calls to `setup_assets` in isolation measured `6.628s`, whereas building a single template asset directory and `BASE_DRAFT_ASSETS` JSON once at startup and resetting via `cp -R "$work/template" "$work/assets"` measured `0.482s` (>90% faster fixture setup, saving >5s per run). In addition, lines 152-186 re-test 4 `render-release-notes` error modes (missing section, empty section, duplicate section, missing file) already exhaustively covered by `bin/test-release-notes:101-162`.
- Recommended fix: Build the 4 asset tarballs and `BASE_DRAFT_ASSETS` JSON once into `$work/template`, make `setup_assets` copy from `$work/template` and reuse `$BASE_DRAFT_ASSETS`, and trim the changelog failure block to 1 representative rejection confirming `publish-release` aborts before calling `gh release create`.

#### 3. Five sequential tests in `internal/cli` (`0.730s` of the `0.903s` sequential phase) violate ADR-0011 by using `t.Setenv` or mutating shared `$HOME`

- Locations: `internal/cli/command_query_test.go:61` (`TestQueryUpdatedUsesCommittedRecordHistory`, `0.250s`), `internal/cli/command_query_test.go:329` (`TestQueryArchiveProspectiveBatch`, `0.110s`), `internal/cli/command_query_test.go:382` (`TestQueryUpdatedBatchedSelectionAndShortCircuit`, `0.120s`), `internal/cli/command_sh_test.go:20,51` (`TestShRunsCommandInTaskCheckout`, `0.160s`), `internal/cli/hooks_test.go:96-243` (`TestHookExpandsTildeViaConfigurationPath`, `0.090s`).
- Rationale: In `internal/cli`, 7 sequential tests delay the parallel phase by `0.903s` (`0.790s` summed). Five of those tests (92% of sequential test time) do not need process-global mutation:
  - `command_sh_test.go:51` calls `t.Setenv("SH_TEST_VALUE", "inherited")` even though production `shellTask` (`internal/cli/command_sh.go:80`) already forwards `Environment: streams.Env` to `runner.Run`.
  - `command_query_test.go:329` calls `t.Setenv("GIT_COMMITTER_DATE", ...)` solely so `commitFixtureFiles` stamps a `2024-03-01` date; `command_query_test.go:61,382` similarly stamp fixture commits and set `2024-04-01` for `tasks archive` only to verify that the archive commit timestamp does not overwrite the ticket's `updated:` date (which holds equally when archiving at current wall time and checking `updated:today` returns empty while `updated:2024-03-02` / `2024-01-15` still match).
  - `hooks_test.go:96-243` writes a fixed `$HOME/post-checkout` file inside the shared `TestMain` `$HOME` directory and runs sequentially, while 3 of its 4 subtests (`bare tilde`, `tilde slash`, `tilde user`) duplicate the parallel `TestHookTildeRespectsIOEnvHome` (`hooks_test.go:277-437`) and its 4th subtest (`relative hooksPath`, line 217) does not touch `$HOME` at all. Production `expandHooksPath` (`internal/cli/hooks.go:64-82`) resolves `~` and `~/` via `streams.userHomeDir()` and delegates `~user` to `git.ConfigurationPath`.
- Recommended fix: Pass `IO{Env: withEnv(nil, "SH_TEST_VALUE=inherited")}` in `TestShRunsCommandInTaskCheckout` and enable `t.Parallel()`. Add `commitFixtureFilesAt(t, dir, msg, when, names...)` (using explicit `git.Signature{When: when}` in `WriteCommit`) and an env-accepting `systemGitEnv` variant so all 3 `command_query_test.go` tests drop `t.Setenv` and enable `t.Parallel()`. In `hooks_test.go`, move `relative hooksPath` to a parallel test, remove the duplicate `tilde user` subtest, and verify the `IO.Env == nil` fallback via `expandHooksPath("~", IO{})` or a unique `os.MkdirTemp(home, "hooks-*")` subdirectory so it never writes a shared `$HOME/post-checkout` file.

#### 4. `TestStatusWatchInteractivePTY` relies on fixed 220ms wall-clock timeouts (slow and load-sensitive)

- Locations: `internal/cli/command_status_watch_test.go:589-683` (`TestStatusWatchInteractivePTY`, `0.720s`; sequential subtests `styled` and `alias-no-color` at lines 625-682).
- Rationale: Each of the 2 sequential subtests uses `context.WithTimeout(context.Background(), 220*time.Millisecond)` (`440ms+` pure wall-clock wait) and asserts `len(frameParts)-1 >= 2` (`"expected >= 2 watch frames over 220ms"`). This directly contradicts ADR-0011 ("Do not use fixed wall-clock sleeps to coordinate concurrent writers, tailers, or PTY readers") and can flake under parallel CPU contention if opening the repository and rendering two 100ms ticks takes >220ms.
- Recommended fix: Run both subtests in parallel and replace the fixed `220ms` deadline with a generous safety deadline (e.g., `2*time.Second`) that cancels `ctx` as soon as 2 watch frames (`\x1b[?2026h\x1b[H`) have been observed on the PTY stream.

### Medium Impact

#### 5. `TestShowLatestTask/highest-number-in-shared-store` runs a redundant 70-invocation triple loop (slowest subtest in the repo)

- Locations: `internal/cli/command_show_test.go:53-102` (`1.72s` isolated, `3.09s` under full-suite load).
- Rationale: Lines 73-93 run a triple nested loop over 7 statuses x 2 worktrees x 5 CLI runs (`show`, `show --raw`, `show EXAMPLE-10`, `show 10 --raw`, `show example-2`) = 70 full `cli.Run` + libgit2 repository-open calls. Production `show` (`internal/cli/command_show.go:24-44`) calls `tasks.ReadLatest()` / `tasks.ReadForDisplay()` and never parses or branches on `Status:`. Moreover, `run(t, cwd, "show", "example-2")` executes 14 identical times inside the status loop even though `EXAMPLE-2 Task.md` never changes.
- Recommended fix: Hoist `show example-2` out of the status loop (2 calls instead of 14), exercise the 4 flag/argument combinations across both worktrees once (8 calls), and verify status-agnostic display across representative statuses (`open`, `merged`, `unknown`) with a single `show` call each (~15 CLI runs total instead of 70, preserving all distinct coverage).

#### 6. End-to-end `internal/cli` workflow matrices duplicate cheaper unit and single-task tests

- Locations:
  - `internal/cli/program_status_test.go:257-455` (`TestProgramStatusGatingConditions`, `TestProgramStatusConfigAndEnvPrecedence`) vs `internal/terminal/program_status_test.go:79-115` (`TestNewProgramStatusGating`) and `internal/cli/config_test.go:220` (`TestResolveLaunchOptionsTerminalStatusError`) / `internal/config/config_test.go`.
  - `internal/cli/command_run_test.go:167-237` (`TestRunMultipleTasksStopsOnBlocker`, 5 parallel subtests = `6.60s` wall-sum) vs `internal/cli/workflow_test.go:257-310` (`TestRunKeepsWorkOnFailureOrInterruption`, 5 subtests = `4.69s` wall-sum) and `internal/cli/workflow_test.go:556-602` (`TestMergeConflictRetainsTaskAndRetryUsesCurrentTip`).
  - `internal/cli/presentation_test.go:42-105` (`TestMergeConflictPresentation`, 4 subtests = `~3.2s` wall-sum) and `internal/cli/presentation_test.go:128-157` (`TestCreateConfirmationOnTerminal`).
  - `internal/cli/command_archive_test.go:16-107` (`TestArchiveRoundTrip`, `#1` CPU consumer in `internal/cli` pprof at `1.38s` cumulative CPU) vs `internal/store/archive_optimization_test.go` and `internal/store/archive_test.go`.
- Rationale:
  - `program_status_test.go` provisions 22 full Git repos + worktrees + merges + PTYs. Four gating subtests (`outside tmux`, `empty tmux`, `non-terminal stdout`, `dumb terminal`) duplicate `terminal.TestNewProgramStatusGating`, `preflight error` (`run 999`) and `non-launch command` (`list`) each build a fresh repo and create a task unnecessarily, and all 4 `TestProgramStatusConfigAndEnvPrecedence` subtests run full `run`/`go` commits + merges to test pure boolean precedence in `resolveLaunchOptions` (`internal/cli/config.go:27-44`).
  - `TestRunMultipleTasksStopsOnBlocker` runs 5 full 3-task workflows (`merge-conflict`, `needs-attention`, `nonzero-exit`, `dirty-worktree`, `missing-task`), even though production `launchTaskWithOptions` (`internal/cli/launch.go:91-95`) is a single `for _, n := range a.numbers() { if err = runLaunchTask(...); err != nil { break } }` loop and every single-task blocker is already tested in `workflow_test.go`.
  - `TestMergeConflictPresentation` creates 4 separate repos + Pi runs + conflicting commits to verify 4 terminal/color modes on `tasks merge 1`, even though `mergeWork` (`internal/cli/merge.go:114-142`) leaves `main` and the worktree intact on conflict and `tasks merge 1` is safely retryable on a `blocked` task. Similarly, `TestCreateConfirmationOnTerminal` runs the non-TTY `"Scripted"` assertion 3 identical times inside the 3-mode terminal loop.
  - `TestArchiveRoundTrip` runs all ~27 CLI queries and rejected-mutation checks 3 times (`{999, 0, false}`, `{1000, 1000, true}`, `{42017, 42000, true}`), duplicating the entire `prospective: true` CLI suite solely to verify `42017 -> archive/42000` bucket arithmetic (`internal/store/archive.go:18-20`).
- Recommended fix: Keep 1-2 CLI integration wiring checks in `program_status_test.go` and move gating/precedence matrices to unit tests of `resolveLaunchOptions` / `terminal.NewProgramStatus` (and share one repo for read-only `run 999` / `list` checks). Trim `TestRunMultipleTasksStopsOnBlocker` to 2 cases (`nonzero-exit` + `missing-task`). Share one conflict fixture across all 4 terminal modes in `TestMergeConflictPresentation` and hoist the `"Scripted"` check out of the loop in `TestCreateConfirmationOnTerminal`. Run `TestArchiveRoundTrip` for 2 cases (`{999, 0, false}` and `{42017, 42000, true}`) and add a <1ms unit test for `archiveBucket` boundary numbers in `internal/store`.

#### 7. `TestConfigurationParseCacheBoundsAndLifetime` writes and parses ~37 MiB of config files (slowest test in `internal/git`)

- Locations: `internal/git/config_parse_cache_test.go:341-430` (`TestConfigurationParseCacheBoundsAndLifetime/handle-local` `0.59s`, `/shared-pool` `0.58s`), `internal/git/config_include_policy.go:19-20` (`configurationParseCacheEntries = 128`, `configurationParseCacheBytes = 8 << 20`).
- Rationale: Both subtests use the production 128-entry and 8 MiB limits directly, writing and libgit2-parsing 256 small files, 8 files of 2.67 MiB (~21.3 MiB), and 2 files of 8 MiB parsed twice (~32 MiB read).
- Recommended fix: Add `maxEntries` and `maxBytes` fields on `configurationParseCache` (defaulting to `configurationParseCacheEntries` / `configurationParseCacheBytes` when zero) and test entry-eviction, byte-eviction, and oversized-entry rejection with small bounds (e.g., 4 entries / 1 KiB) in <5ms, plus a constant check asserting the production defaults.

#### 8. Routine Git CLI subprocesses (`runStoreGit` / `systemGit`) remain where in-process libgit2 helpers already exist

- Locations:
  - `internal/store/topics_test.go:111,119,165,173,177,186,397` (`TestRecordedTopicsReadsOnlyDirtyWorkingFiles`, `TestInspectorReusesHandleAndDetectsChanges`) and `internal/store/watch_cache_test.go:144` (`TestInspectorRefWitnessCacheAndInvalidation`).
  - `internal/cli/cleanup_branches_test.go:26`, `internal/cli/command_cleanup_test.go:40`, `internal/cli/default_target_branch_test.go:288`, `internal/cli/prefix_test.go:99`.
  - `internal/cli/workflow_test.go:588` (`TestMergeConflictRetainsTaskAndRetryUsesCurrentTip`).
- Rationale: Eight of the 14 `runStoreGit` subprocess calls in `internal/store` perform routine `add`, `reset HEAD`, `rm`, `rm --cached`, and `checkout --detach HEAD` mutations that can be executed in-process via existing `editIndex` (`internal/store/local_fixture_test.go:14`) and writing `<id>\n` to `<tasksGitDir>/HEAD` (matching `fixtureDetachHead` in `internal/cli/git_fixture_test.go:205`). Four `systemGit(..., "symbolic-ref", ...)` calls in `internal/cli` merely write `"ref: <target>\n"` to a loose ref file and can use a `writeFixtureSymbolicRef` sibling of `writeFixtureLooseRef` (`internal/cli/git_fixture_test.go:106`). Separately, `workflow_test.go:588` runs raw `exec.Command("git", "merge", "--no-edit", "main")` without `systemGit`'s `-c core.hooksPath=/dev/null -c commit.gpgsign=false` isolation flags.
- Recommended fix: Replace routine index/detach/symbolic-ref subprocesses with in-process helpers, retaining `runStoreGit`/`systemGit` strictly for genuine Git CLI interoperability (`update-index --assume-unchanged/--skip-worktree`, `pack-refs`, `merge --squash`, `revert`, `cherry-pick`, `mv`, `config --worktree`), and route `workflow_test.go:588` through an error-returning `systemGit` helper with the same `-c` isolation flags.

#### 9. 57% of `internal/git` wall time (`2.595s` of `4.564s`) is serialized by process-wide `t.Setenv` in 46 tests

- Locations: 46 sequential tests using `t.Setenv` / `injectConfiguration` / `clearSignatureEnvironment` / `detachedActors` across `internal/git/config_*_test.go`, `internal/git/detached_worktree_test.go`, `internal/git/discovery_policy_test.go`, `internal/git/worktree_config_test.go`, `internal/git/signatures_test.go`, `internal/git/rerere_noninterference_test.go`, `internal/git/inspect_test.go`, `internal/git/native_test.go`, `internal/git/encoding_comparison_test.go`, `internal/git/repository_format_safety_test.go`.
- Rationale: Isolated measurement of `internal/git` shows `2.595s` spent in the sequential phase (`62` tests, `2.400s` sum) versus only `1.969s` for the entire parallel phase (`116` tests doing `6.140s` of work, >3x parallelism). Just 5 sequential config/worktree tests (`TestCommandConditionsMatchWithoutReadingFalseTargets` `0.17s`, `TestNativeMergeNeverInterferesWithRerere` `0.16s`, `TestWorktreeConfigMaterialization` `0.14s`, `TestProtectedBareRepositoryDiscovery` `0.14s`, `TestDetachedWorktreeUsesFinalConfiguration` `0.14s`) consume `0.75s` of serial wall time because `internal/git` reads `GIT_CONFIG_*` and `GIT_AUTHOR_*`/`GIT_COMMITTER_*` directly from `os.Getenv`.
- Recommended fix: Mirror ADR-0011's `cli.IO.Env` design with an optional package-internal environment lookup (defaulting to `os.LookupEnv` when nil so production behavior is unchanged) on `Repository` / config-loading entry points, allowing `injectConfiguration` and signature-env tests to inject per-test environments and run with `t.Parallel()`.

#### 10. Duplicated filesystem, racy-stat, index-edit, editor, and session helpers across packages

- Locations:
  - Cross-package filesystem probes: `hasLiteralFile` + `isCaseInsensitivePath` (`internal/cli/command_edit_test.go:13-38`) vs `hasLiteralEntry` + `isCaseInsensitiveDir` (`internal/store/rename_test.go:27-48`).
  - Cross-package racy-stat timestamp helper: `settledAfterInfo` (`internal/cli/command_status_watch_test.go:853-859`) vs `settledAfter` (`internal/store/watch_cache_test.go:317-323`).
  - Within `internal/cli`: `assertStatus` (`internal/cli/workflow_test.go:99-105`) vs `assertTaskStatus` (`internal/cli/command_run_test.go:20-26`); inline `TASK_TEST_EDITOR_HELPER` setup in `TestDefaultTargetBranchCreateAndEditTopicLock` (`internal/cli/default_target_branch_test.go:53-68`) vs `editorFixture` (`internal/cli/editor_test.go:63-89`); `uiStage` (`internal/cli/editor_test.go:250-267`) vs `fixtureEditIndex` / `stageFixtureFiles` (`internal/cli/git_fixture_test.go:271-334`); `writeTestSession` (`internal/cli/command_tail_test.go:35-65`) vs `writeWatchSessionFile` (`internal/cli/command_status_watch_test.go:314-348`).
- Rationale: These helpers are byte-for-byte or structurally identical duplicates maintained in separate files. Note that `internal/testutil` currently has zero internal-package imports (since `internal/git`, `internal/store`, `internal/cli`, `internal/terminal`, and `cmd/tasks` all import it), so only stdlib-only helpers belong in `internal/testutil`.
- Recommended fix: Move `HasLiteralEntry`, `IsCaseInsensitiveDir`, and `SettledAfter(info os.FileInfo, margin time.Duration) time.Time` into `internal/testutil` (keeping `testutil` free of internal dependencies). Within `internal/cli`, collapse `assertStatus` onto `assertTaskStatus(t, root, 1, status)`, reuse an `editorEnv(t)` helper in `default_target_branch_test.go`, replace `uiStage` with `fixtureEditIndex`, and unify `writeTestSession` onto `writeWatchSessionFile`.

### Low Impact

#### 11. `TestMergeFFEmptyAndValuelessSettings` invokes full `tasks run --no-merge` Pi workflows 5 times just to seed a 1-commit task branch

- Locations: `internal/cli/workflow_test.go:749-810` (5 parallel subtests summing `~4.2s` wall-sum under load).
- Rationale: Each subtest runs `taskWorkflowFixture` + `create` + `invokePi("run", "1", "--no-merge")` solely to create a `task/example-1` branch with one commit (`delivered.txt`) before exercising `tasks merge 1`. Other merge tests (such as `internal/cli/topic_test.go:393-395`) seed a mergeable task branch directly via `fixtureAddBranchWorktree` + `commitImplementation` without invoking Pi launch or session-file machinery.
- Recommended fix: Seed `task/example-1` via `fixtureAddBranchWorktree` + `commitImplementation`, and optionally verify `invalid-bool-errors` before a mutating case on the same fixture.

#### 12. `TestBootstrapMissingLocalBranchNeverContactsRemotes` panics in network-restricted sandboxes on `httptest.NewServer`

- Locations: `internal/store/bootstrap_test.go:165-171`.
- Rationale: This is the only test in the repository that binds a TCP loopback socket (`httptest.NewServer`). Inside a sandbox that denies socket `bind()` (such as `nono`, which ADR-0011 explicitly aims to support for `tasks run` and periodic sweeps), `httptest.NewServer` panics with `listen tcp6 [::1]:0: bind: operation not permitted`, aborting the entire `internal/store` test binary before its remaining parallel tests complete.
- Recommended fix: Probe `net.Listen("tcp", "127.0.0.1:0")` before starting `httptest.NewUnstartedServer`: if `CI` is unset and `bind` fails with `EPERM`/`EACCES`, skip only the HTTP-URL subcases while still running the `nil`, `/missing/repository.git`, and SSH-alias subcases (keep failing hard when `CI` is set).

#### 13. Independent release-script tests run serially in `bin/ci` and `.github/workflows/ci.yml`

- Locations: `bin/ci:8-13`, `.github/workflows/ci.yml:36-41`.
- Rationale: `bin/test-release-notes`, `bin/test-release-tag`, and `bin/test-publish-release` operate on completely isolated `/tmp` directories and mock `gh` shims, yet run sequentially after `bin/test`, adding ~15s-24s of serial wall time to every local `bin/ci` and GitHub Actions run.
- Recommended fix: In addition to caching `setup_assets` in `bin/test-publish-release` (Finding 2), run the three independent shell test scripts concurrently in `bin/ci` (capturing logs and propagating any non-zero exit status) so their wall time overlaps.

## Closed (2026-12-01T09:01:19Z)

Split approved findings from this audit into focused tasks:

- TASKS-153: Replace raw OpenPTY calls with CapturePTY and remove fixed timeouts in TestStatusWatchInteractivePTY (Findings 1 and 4)
- TASKS-154: Cache fixture assets in test-publish-release and run release shell tests concurrently in CI (Findings 2 and 13)
- TASKS-155: Remove unnecessary t.Setenv and shared HOME mutations to parallelize five sequential CLI tests (Finding 3)
- TASKS-156: Trim redundant loops and fixtures in CLI show, archive, presentation, run, and merge-ff tests (Findings 5, 6 partial, and 11)
- TASKS-157: Move program_status gating and config-precedence matrices from CLI end-to-end tests to unit tests (Finding 6 `program_status_test.go`)
- TASKS-158: Use small test bounds in TestConfigurationParseCacheBoundsAndLifetime (Finding 7)
- TASKS-159: Replace routine test Git subprocesses with in-process helpers and isolate git merge in workflow_test.go (Finding 8)
- TASKS-160: Consolidate duplicated filesystem, racy-stat, index-edit, editor, and session test helpers (Finding 10)
- TASKS-161: Avoid httptest.NewServer panic in TestBootstrapMissingLocalBranchNeverContactsRemotes inside sandboxes (Finding 12)

Deferred findings:

- Finding 9 (adding per-test environment lookup plumbing to `internal/git` to parallelize 46 `t.Setenv` tests): Deferred. `internal/git` (~4.6s) is already off the critical path behind `internal/cli` (~10.3s) during `go test ./...`, ADR-0011 explicitly accepts keeping global-state tests sequential, and plumbing custom env lookups across `internal/git` alongside native libgit2 C `getenv` calls adds invasive production code surface for no full-suite wall-time improvement.
