# TASKS-237: Normalize CRLF input to LF in store.WithDescription for LF task files

Status: merged

## Description

From `TASKS-229` (finding #4, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

In `store.WithDescription` (`internal/store/task.go:443-516`, specifically lines `489-499`), when `descEOL == "\r\n"`, the new description body is normalized to CRLF via `strings.ReplaceAll(normalizeLF(trimmed), "\n", "\r\n")`. When `descEOL == "\n"`, line `489` keeps `formatted := trimmed` without calling `normalizeLF`. Passing CRLF input via `tasks edit NUMBER --body-file` or `--body` into an LF task file injects mixed CRLF/LF line endings into `## Description` (even though line `497` normalizes both sides to LF for equality), and subsequent edits calling `contentEOL(content)` (`internal/store/task.go:400-405`) then detect `\r\n` and emit CRLF into other sections.

## Fix Approach

- In `internal/store/task.go:489-492`, initialize `formatted := normalizeLF(trimmed)` before the `if descEOL == "\r\n"` branch so LF task files always receive LF line endings and CRLF task files always receive CRLF line endings.
- Add a unit test in `internal/store/task_test.go` verifying that `WithDescription` normalizes CRLF input to LF for LF task files and LF input to CRLF for CRLF task files, including idempotent no-op detection.

## Verification

- Run `go test -race -count=1 ./internal/store -run 'Test.*Description|Test.*EOL|Test.*Edit'`.
- Run `bin/vet` and `bin/check-format`.
