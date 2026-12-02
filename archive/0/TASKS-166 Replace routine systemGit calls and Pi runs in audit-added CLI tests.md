# TASKS-166: Replace routine systemGit calls and Pi runs in audit-added CLI tests

Status: merged

## Description

Follow-up from the final review sweep of audit commits `2925cfa..7b1506e` (TASKS-138 and TASKS-147 vs TASKS-156 and TASKS-159).

### Problem

Two CLI tests introduced during the audit contradict ADR-0011 and the test-suite cleanups made in TASKS-156 and TASKS-159:

1. `TestDestinationChangesAndRequireCleanAuditErrors` (`internal/cli/cleanup_destination_test.go:597,604`) runs `systemGit(t, root, "add", "staged.txt")` and `systemGit(t, root, "reset", "--hard", "HEAD")` for routine staging/reset instead of using in-process index helpers (`stageFixtureFiles` / `fixtureEditIndex` + `os.Remove`).
2. `TestMergeSSHRevocationDiagnosticSanitizesTTY` (`internal/cli/presentation_test.go:387-415`) invokes full `wf.invokePi(..., "run", "1", "--no-merge")` workflows twice (`0.67s` per subtest) solely to create a signed commit on `task/example-1` before running `tasks merge 1`, repeating the exact pattern TASKS-156 eliminated in `TestMergeFFEmptyAndValuelessSettings` (`internal/cli/workflow_test.go:749`).

### Fix Approach

- In `TestDestinationChangesAndRequireCleanAuditErrors` (`internal/cli/cleanup_destination_test.go:597,604`), replace `systemGit(t, root, "add", "staged.txt")` with `stageFixtureFiles(t, repo, "staged.txt")` and replace `systemGit(t, root, "reset", "--hard", "HEAD")` with removing `staged.txt` from the index via `fixtureEditIndex` (deleting the entry) and `os.Remove(filepath.Join(root, "staged.txt"))`. Retain `systemGit` strictly for `update-index --assume-unchanged` / `--no-assume-unchanged`.
- In `TestMergeSSHRevocationDiagnosticSanitizesTTY` (`internal/cli/presentation_test.go:387-415`), replace `taskWorkflowFixture` + `wf.invokePi(..., "run", "1", "--no-merge")` with `fixture(t)` + `fixtureAddBranchWorktree(t, repo, "task/example-1", worktree, "main")` and write the signed commit directly in that worktree before running `tasks merge 1`.

### Verification

- `go test -race -v -count=1 ./internal/cli -run 'TestDestinationChangesAndRequireCleanAuditErrors|TestMergeSSHRevocationDiagnosticSanitizesTTY'`
