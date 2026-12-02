# TASKS-184: Add Store.ScanSummaries to avoid retaining full Content strings on summary-only commands

Status: merged

## Description

Split from TASKS-167 (Performance audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 9).

### Problem

`tasks list`, `tasks search`, `tasks recent`, `tasks status`, `tasks check`, and `tasks tail` (without `NUMBER`) all call `Store.Scan` (`internal/store/task.go:651-676`) and never read `Task.Content` (`internal/cli/command_listing.go:29`, `internal/cli/status.go:107`, `internal/cli/command_tail.go:27`, `internal/cli/command_check.go:18`), yet `Store.Scan` converts every ticket's raw `[]byte` into `string(data)` and retains the full Markdown body on every returned `Task` (including all archived tickets when `--include-archived` is passed). Likewise, `ScanCache.ScanSummaries` in prospective mode (`internal/store/task.go:778-781`) calls `store.Scan(false)` and immediately zeroes `tasks[i].Content = ""`.

### Fix Approach

- Add a `Store.ScanSummaries(includeArchived bool) ([]Task, error)` method in `internal/store/task.go` that performs the exact same strict validation (UTF-8, heading/title validity, status parsing, duplicate/filename checks) without storing full `Content` on returned `Task` values (keeping full `Content` retention in `Store.Scan` / `ScanArchiveCandidates`).
- Update `listTasks`, `statusTask`, `inferActiveTask`, `check`, and prospective `ScanCache.ScanSummaries` to call `Store.ScanSummaries`.
- Add unit tests in `internal/store/task_test.go` verifying `ScanSummaries` matches `Scan` on all metadata fields and validation errors while returning empty `Content`.

### Verification

- `go test -race ./internal/store ./internal/cli -run 'Test.*Scan|Test.*List|Test.*Search|Test.*Status|Test.*Check|Test.*Tail'`
