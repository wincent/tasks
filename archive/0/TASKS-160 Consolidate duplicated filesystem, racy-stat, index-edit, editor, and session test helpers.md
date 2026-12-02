# TASKS-160: Consolidate duplicated filesystem, racy-stat, index-edit, editor, and session test helpers

Status: merged

## Description

Split from TASKS-135 (Test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 10).

### Problem

Identical or structurally duplicate test helpers are maintained separately across `internal/cli` and `internal/store`:

- Cross-package filesystem probes: `hasLiteralFile` + `isCaseInsensitivePath` (`internal/cli/command_edit_test.go:13-38`) vs `hasLiteralEntry` + `isCaseInsensitiveDir` (`internal/store/rename_test.go:27-48`).
- Cross-package racy-stat timestamp helper: `settledAfterInfo` (`internal/cli/command_status_watch_test.go:853-859`) vs `settledAfter` (`internal/store/watch_cache_test.go:317-323`).
- Within `internal/cli`:
  - `assertStatus` (`internal/cli/workflow_test.go:99-105`) vs `assertTaskStatus` (`internal/cli/command_run_test.go:20-26`).
  - Inline `TASK_TEST_EDITOR_HELPER` setup in `TestDefaultTargetBranchCreateAndEditTopicLock` (`internal/cli/default_target_branch_test.go:53-68`) vs `editorFixture` (`internal/cli/editor_test.go:63-89`).
  - `uiStage` (`internal/cli/editor_test.go:250-267`) vs `fixtureEditIndex` / `stageFixtureFiles` (`internal/cli/git_fixture_test.go:271-334`).
  - `writeTestSession` (`internal/cli/command_tail_test.go:35-65`) vs `writeWatchSessionFile` (`internal/cli/command_status_watch_test.go:314-348`).

### Fix Approach

- Add stdlib-only `HasLiteralEntry`, `IsCaseInsensitiveDir`, and `SettledAfter(info os.FileInfo, margin time.Duration) time.Time` helpers to `internal/testutil` (keeping `internal/testutil` free of internal package imports), and update callers in `internal/cli` and `internal/store` to use them.
- Within `internal/cli`, collapse `assertStatus` onto `assertTaskStatus(t, root, 1, status)`, extract/reuse an `editorEnv(t)` helper in `default_target_branch_test.go`, replace `uiStage` with `fixtureEditIndex` / `stageFixtureFiles`, and unify `writeTestSession` onto `writeWatchSessionFile` (or a single shared session-fixture helper).

### Verification

- `go test -race ./internal/testutil ./internal/store ./internal/cli`
