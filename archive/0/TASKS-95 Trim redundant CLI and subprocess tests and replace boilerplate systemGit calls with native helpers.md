# TASKS-95: Trim redundant CLI and subprocess tests and replace boilerplate systemGit calls with native helpers

Status: merged

## Description

Split from TASKS-82.

CLI and executable tests spend significant time spawning unnecessary `git` and test-binary subprocesses and re-running full end-to-end matrices already covered by in-memory unit tests:

- **Trim redundant E2E matrices in `program_status_test.go` and `launch_test.go`** (`internal/cli/program_status_test.go:377-696`, `internal/cli/launch_test.go:78-154,183-328`, cf. `internal/cli/config_test.go:687-747,905-964`): Trim `TestProgramStatusConfigAndEnvPrecedence` (16 full repo+PTY+merge fixtures duplicating `TestResolveTerminalStatus`, `TestProgramStatusGatingConditions`, and invalid-env tests) to 3-4 integration wiring checks; trim `TestLaunchModelAliases` (24 full launch cycles duplicating `TestResolveModel`) to 1-2 representative cases per command; combine `TestLaunchInvalidConfigFailsBeforeMutatingState` and `TestLaunchInvalidTerminalStatusEnvFailsBeforeMutatingState` into one table-driven test; and trim `TestEditorOracleSelectedFileAndLinkedCheckout` (`internal/cli/query_editor_oracle_test.go:75-188`) from 4 editor-subprocess cycles to 2 (`1` and `linked`).
- **Remove redundant subprocess executable tests** (`cmd/tasks/main_test.go:63-77,107-150,238-355`, `internal/cli/command_listing_test.go:208-238`, `internal/cli/command_fixture_test.go:20-29`, `internal/git/native_test.go:633-655`): Remove `TestExecutableMergeConflictOutput` (duplicates `TestMergeConflictPresentation`), `TestExecutableGoReferenceError` and `TestExecutableConfigOutsideRepository` (duplicate in-process CLI tests without exercising `main.go`-specific behavior), `TestListingProcessPartialJSONAndExitStatus` plus the single-use `TASK_TEST_COMMAND_HELPER` hook (duplicates `TestListingPartialResultsAndStatusWarnings`), and `TestNoGitOrPythonOnPATH` (strictly subsumed by OS exec denial in `cmd/tasks/denial_test.go`).
- **Replace ~60 unnecessary `systemGit` calls in `internal/cli/` with existing native helpers** (`internal/cli/git_fixture_test.go:15-16`, `cleanup_branches_test.go`, `cleanup_destination_test.go`, `command_archive_test.go`, `command_query_test.go`, `topic_test.go`, `default_target_branch_test.go:107-108`, `command_go_test.go:51`): Convert setup/assertion boilerplate (`status --porcelain`, `worktree add/remove`, `branch`, `add`/`commit`, `show`/`ls-tree`/`ls-files`) to in-process native helpers while keeping `systemGit` strictly for genuine Git CLI interoperability (`merge --squash`, `revert`, `cherry-pick`, `pack-refs`, `symbolic-ref`, `config --worktree`, `mv`, conflict resolution).

## Steps

1. Trim `TestProgramStatusConfigAndEnvPrecedence`, `TestLaunchModelAliases`, and `TestEditorOracleSelectedFileAndLinkedCheckout`, and combine the two invalid-config/env no-mutation tests in `internal/cli/launch_test.go`, confirming every trimmed rule remains covered by existing unit tests.
2. Remove the redundant subprocess tests in `cmd/tasks/main_test.go`, `internal/cli/command_listing_test.go` (and `TASK_TEST_COMMAND_HELPER` in `internal/cli/command_fixture_test.go`), and `internal/git/native_test.go`.
3. Audit `systemGit` call sites across `internal/cli/*_test.go` and replace pure setup/assertion boilerplate with in-process native helpers in `internal/cli/git_fixture_test.go`, preserving real CLI interop tests.
4. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
