# TASKS-140: Isolate unchecked-out destination config and .gitattributes in MergeWouldKeepTree for tasks cleanup

Status: active

## Description

Split from TASKS-134 (Correctness bugs audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 2).

### Problem

In `cleanupIntegrated` (`internal/cli/command_cleanup.go:663-692`, line 691), when `tasks cleanup` (including `--apply`) checks whether a non-ancestor task branch is effectively merged into its recorded destination `dest` and `dest` is not checked out in any worktree (`entry == nil`), it calls `repo.MergeWouldKeepTree(source, tip, dest.ref())` on the caller's repository handle `repo`.

Inside `Repository.mergeWouldKeepTree` (`internal/git/merge_integration.go:164-295`):
- `checkCleanupMergeConfig` reads `git_repository_config_snapshot(&config, repo)`, evaluating the caller's `config.worktree` and caller's `onbranch:` includes instead of shared config in `dest.ref()`'s branch context (violating ADR-0009). This can miss an unsupported `[includeIf "onbranch:<dest>"]` merge policy (allowing destructive cleanup) or let an unrelated caller `config.worktree` merge setting falsely block cleanup.
- `withMergeQuarantine` opens the quarantine handle against `git_repository_path(source)` (retaining the caller's workdir), and `checkCleanupMergeAttrs` passes `flags=0` (`GIT_ATTR_CHECK_FILE_THEN_INDEX`), reading `.gitattributes` from the caller's working tree even though `dest` is not checked out there.

### Fix Approach

- For unchecked-out destinations (`entry == nil`), evaluate `MergeWouldKeepTree` (or an explicit branch-scoped variant/parameter) against `dest.ref()`'s isolated shared configuration context (`effectiveRecords` with `configurationContext{gitdir: commondir, branch: destinationRef}`, matching `BranchConfigurationEntries`).
- Open the quarantine handle bare (without the caller's workdir) and check merge attributes strictly with `GIT_ATTR_CHECK_INDEX_ONLY` against `oursTree` when the destination is not checked out.
- Add regression tests in `internal/git/merge_preflight_quarantine_test.go` and `internal/cli/cleanup_destination_test.go` covering: (1) `[includeIf "onbranch:<dest>"]` unsupported merge policy enforced when cleaning up from another branch, (2) caller `config.worktree` merge policy not leaking into an unchecked-out destination check, and (3) caller workdir `.gitattributes` not affecting an unchecked-out destination check.

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*MergeWouldKeepTree|Test.*Quarantine|Test.*Cleanup'`
- `go test -race ./internal/cli -run 'Test.*Cleanup'`
