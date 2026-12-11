# TASKS-274: Remove unused testutil.RunGitEnv and unexport package-private gittest helpers

Status: merged

## Description

Split from `TASKS-270` (`internal/testutil` and `internal/gittest` findings).

## Problem

Three exported test-helper symbols have zero callers outside their own package:

- `internal/testutil/git.go:30` (`RunGitEnv`): zero external callers anywhere in the repository and no direct unit test in `internal/testutil/git_test.go`; its sole caller `RunGit` (line 24) unconditionally passes `env = nil`.
- `internal/gittest/gittest.go:221` (`WriteIndex`): zero callers outside `internal/gittest/gittest.go`; only called by `UpdateIndexFlags` at line 269.
- `internal/gittest/gittest.go:23` (`TasksBranch`): zero references outside `internal/gittest/` (other test packages use `store.Branch`); only referenced at `internal/gittest/gittest.go:99` and `internal/gittest/gittest_test.go:34`.

## Approach

- Remove `RunGitEnv` from `internal/testutil/git.go` and have `RunGit` call `TryGit(dir, nil, args...)` directly.
- Unexport `WriteIndex` to `writeIndex` (or inline it cleanly into `UpdateIndexFlags`) in `internal/gittest/gittest.go`.
- Unexport `TasksBranch` to `tasksBranch` in `internal/gittest/gittest.go` and update `internal/gittest/gittest_test.go:34` (keeping `MainBranch` exported, which is referenced by `internal/cli`).

## Verification

- `go test -count=1 ./internal/testutil ./internal/gittest ./...`
- `bin/vet`
- `bin/check-format`
