# TASKS-159: Replace routine test Git subprocesses with in-process helpers and isolate git merge in workflow_test.go

Status: merged

## Description

Split from TASKS-135 (Test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 8).

### Problem

Several tests still spawn `git` CLI subprocesses for routine fixture mutations where in-process helpers already exist (violating ADR-0011), and one test runs bare `exec.Command("git", ...)` without hook/signing isolation:

- Eight of the 14 `runStoreGit` subprocess calls in `internal/store/topics_test.go:111,119,165,173,177,186,397` (`TestRecordedTopicsReadsOnlyDirtyWorkingFiles`, `TestInspectorReusesHandleAndDetectsChanges`) and `internal/store/watch_cache_test.go:144` (`TestInspectorRefWitnessCacheAndInvalidation`) perform routine `add`, `reset HEAD`, `rm`, `rm --cached`, and `checkout --detach HEAD` operations that can use existing `editIndex` (`internal/store/local_fixture_test.go:14`) and direct `<tasksGitDir>/HEAD` writes.
- Four `systemGit(..., "symbolic-ref", ...)` calls in `internal/cli/cleanup_branches_test.go:26`, `internal/cli/command_cleanup_test.go:40`, `internal/cli/default_target_branch_test.go:288`, and `internal/cli/prefix_test.go:99` merely write `"ref: <target>\n"` to a loose ref file and can use a `writeFixtureSymbolicRef` sibling of `writeFixtureLooseRef` (`internal/cli/git_fixture_test.go:106`).
- `internal/cli/workflow_test.go:588` (`TestMergeConflictRetainsTaskAndRetryUsesCurrentTip`) runs bare `exec.Command("git", "merge", "--no-edit", "main")` without `systemGit`'s `-c core.hooksPath=/dev/null -c commit.gpgsign=false` isolation flags.

### Fix Approach

- Replace the routine `add`, `reset HEAD`, `rm`, `rm --cached`, and `checkout --detach HEAD` `runStoreGit` calls in `internal/store/topics_test.go` and `internal/store/watch_cache_test.go` with in-process `editIndex` / direct `HEAD` helpers.
- Add `writeFixtureSymbolicRef` in `internal/cli/git_fixture_test.go` and replace the 4 `systemGit(..., "symbolic-ref", ...)` calls in `internal/cli`.
- Retain `runStoreGit` and `systemGit` strictly for genuine Git CLI interoperability fixtures (`update-index --assume-unchanged/--skip-worktree`, `pack-refs`, `merge --squash`, `revert`, `cherry-pick`, `mv`, `config --worktree`).
- Route `internal/cli/workflow_test.go:588` through an error-returning `systemGit` helper with the same `-c core.hooksPath=/dev/null -c commit.gpgsign=false` isolation flags.

### Verification

- `go test -race ./internal/store -run 'TestRecordedTopics|TestInspector'`
- `go test -race ./internal/cli -run 'Test.*Cleanup|TestDefaultTargetBranch|Test.*Prefix|TestMergeConflictRetainsTaskAndRetryUsesCurrentTip'`
