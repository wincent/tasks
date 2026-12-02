# TASKS-188: Replace routine git config subprocesses in topic_test.go and cleanup_destination_test.go

Status: active

## Description

Split from TASKS-170 (Test suite quality audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 4).

### Problem

`TestTopicMergeResolvesSignaturesInDestinationContext` (`internal/cli/topic_test.go:255-350`) spawns 26 routine `systemGit(..., "config", ...)` subprocesses across its 5 subtests (`topic_test.go:280-283, 292-295`, consuming ~3.76 CPU-seconds), and `TestCleanupUncheckedOutTopicPreflightAndWorktreeConfig` (`internal/cli/cleanup_destination_test.go:534-535`) spawns 4 more `systemGit(..., "config", "--worktree", ...)` subprocesses. Unlike `topic_test.go:229` (which explicitly exercises a worktree config written by `git config --worktree`), these 30 calls are routine fixture setup writing INI keys into `<gitdir>/config.worktree` or removing `user.name`/`user.email` from `.git/config`.

### Fix Approach

- Add an in-process helper `writeFixtureWorktreeConfig(t, dir, content)` in `internal/cli/git_fixture_test.go` (writing `<gitdir>/config.worktree` via `writeSafetyFile`) and an in-process helper to strip `user.name`/`user.email` from `.git/config` (or initialize a fixture repo without them).
- Replace the 26 `systemGit(..., "config", ...)` calls in `internal/cli/topic_test.go:280-296` and the 4 calls in `internal/cli/cleanup_destination_test.go:534-535` with these in-process helpers, keeping `topic_test.go:229` as the Git CLI interoperability check.

### Verification

- `go test -race -v -count=1 ./internal/cli -run 'TestTopicMergeResolvesSignaturesInDestinationContext|TestCleanupUncheckedOutTopicPreflightAndWorktreeConfig|TestTopicMergeUsesBranchConfig'`
