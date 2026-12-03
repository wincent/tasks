# TASKS-271: Pin refs/heads/tasks HEAD before reading ticket in editTask and saveArtifacts

Status: merged

## Description

Split from `TASKS-268` (Findings 1 and 2; ADR-0009 optimistic metadata pinning).

## Problem

Two metadata writers still capture `refs/heads/tasks` `HEAD` after reading working-tree state instead of pinning it beforehand, creating TOCTOU windows against direct external `git commit` updates on the `tasks` branch:

1. `internal/cli/editor.go:269-293` (`editTask`): After reopening `session` and `tasks` post-editor, `editTask` calls `tasks.ReadWorking(n)` (line 269) and `os.Lstat(task.Path)` (line 279) before reading `tasks.Head()` (line 287), and passes that late `head.ID` as `ExpectedRefs[store.Branch]` to `RenameTask` (line 296) or `CommitFiles` (line 315). If a direct Git commit modifies `task.Path` and advances `refs/heads/tasks` between `os.Lstat` and `tasks.Head()`, the stale editor draft can silently overwrite the concurrent commit.
2. `internal/cli/command_artifacts.go:79-130` (`saveArtifacts`) and `internal/store/artifacts.go:88-118` (`Session.CommitArtifacts`): `saveArtifacts` reads the ticket via `tasks.ReadWorking(a.number())` (line 83), checks collisions, and reads all input files from disk before calling `invocation.session.CommitArtifacts(tasks, task, files)` (line 129), where `CommitArtifacts` re-snapshots `preview.Head()` at line 100. Because `CommitFiles`'s `artifactDirectory != ""` branch (`internal/store/commit.go:286-288`) only checks the new artifact paths and does not re-verify that the task still exists or remains unarchived, an external commit that archives or deletes the task while input files are being read can leave artifacts committed under `storage/<ID>/` for an archived or deleted task.

## Approach

- In `internal/cli/editor.go` (`editTask`), read `head, err := tasks.Head()` immediately before `tasks.ReadWorking(n)` (matching `internal/cli/mutate.go:34`, `internal/cli/command_edit.go:133,175`, `internal/store/archive.go:77`, `internal/store/archive_batch.go:86`, and `internal/cli/merge.go:196`) and pass that pre-read `head.ID` to `session.RenameTask` / `session.CommitFiles`.
- In `internal/store/artifacts.go` (`Session.CommitArtifacts`), accept `expected git.ID` (matching `Session.RenameTask` and `writeTask`) and pin `ExpectedRefs: map[string]git.ID{Branch: expected}` without re-reading `preview.Head()`.
- In `internal/cli/command_artifacts.go` (`saveArtifacts`), capture `head, err := tasks.Head()` before `tasks.ReadWorking(a.number())` and pass `head.ID` to `invocation.session.CommitArtifacts`. Update existing test callers in `internal/store/preview_test.go`, `internal/store/commit_test.go`, and `internal/store/archive_optimization_test.go`.
- Add focused regression tests in `internal/store/commit_test.go` (or `internal/cli/command_artifacts_test.go` / `internal/cli/editor_test.go`) verifying that a stale expected `HEAD` causes `CommitArtifacts` and `editTask` to fail instead of overwriting or attaching artifacts after `refs/heads/tasks` advances.

## Verification

- `go test -count=1 ./internal/store ./internal/cli`
- `bin/vet`
- `bin/check-format`
