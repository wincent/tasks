# TASKS-139: Allow nested paths in preflightWorktree so tasks store works on prospective checkouts

Status: active

## Description

Split from TASKS-134 (Correctness bugs audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 1).

### Problem

When `refs/heads/tasks` exists locally with tickets but the `tasks/` linked worktree has not yet been materialized on disk (for example, after fetching `refs/heads/tasks` in a fresh clone), `tasks store` (`saveArtifacts` at `internal/cli/command_artifacts.go:77-130`) obtains a prospective `*store.Store` (`preview.Prospective() == true`). `Session.CommitArtifacts` (`internal/store/artifacts.go:88-119`, lines 98 and 104-107) builds `changes` keyed by `"storage/<ID>/<name>"` and calls `preview.ValidateContents(changes)` before `s.Ensure()`.

`Store.ValidateContents` (`internal/store/preview.go:172-183`) calls `Repository.ValidateProspectiveWorktreeContents` -> `preflightWorktree` (`internal/git/worktree_config.go:46-75`), which unconditionally rejects any path containing `"/"` at lines 71-73 with `"prospective content must be a root regular file"`. As a result, `tasks store` unconditionally fails before `tasks/` is bootstrapped.

### Fix Approach

- Update `preflightWorktree` (`internal/git/worktree_config.go:46-75`) and the doc comment on `ValidateProspectiveWorktreeContents` to accept nested repository-relative paths validated by `literalPath(path)` rather than rejecting `"/"`, while continuing to reject invalid/unsafe paths and continuing to validate clean filters and working-tree encoding in the prospective index (including applying any `.gitattributes` entries in `contents` before cleaning).
- Add regression tests exercising both `Session.CommitArtifacts` in `internal/store` and `tasks store` in `internal/cli/command_artifacts_test.go` when `tasks/` does not yet exist on disk (prospective store).

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Prospective|Test.*WorktreeConfig'`
- `go test -race ./internal/store ./internal/cli -run 'Test.*Artifact|Test.*Store'`
