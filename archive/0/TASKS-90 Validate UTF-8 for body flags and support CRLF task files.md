# TASKS-90: Validate UTF-8 for body flags and support CRLF task files

Status: merged

## Description

Split from TASKS-84.

Two high-severity task-store data-integrity bugs affect reading and writing task Markdown:

- **`--body` and `--body-file` skip UTF-8 validation** (`internal/cli/command_store.go:58-79`, cf. `internal/cli/editor.go:120-122,185-187`, `internal/store/task.go:421-423`): Interactive editing rejects non-UTF-8 input and `store.readTaskEntry()` refuses to read any task file containing invalid UTF-8 (`task must be UTF-8`), but `withTaskStore` never checks `utf8.ValidString(body)` for `--body` or `--body-file`. Running `tasks create`, `tasks comment`, or `tasks close` with invalid UTF-8 commits an unreadable file to `refs/heads/tasks` and breaks subsequent `list`, `check`, `show`, and `edit` commands.
- **`store.Status`, `store.WithStatus`, and `store.Topic` fail on CRLF (`\r\n`) task files** (`internal/store/task.go:20,78-99,108-126`, cf. `internal/store/conflict.go:11`, `internal/store/prefix.go:45`, `internal/store/preview_test.go:72`): Despite native CRLF smudging/cleaning support, `statusLine` (`(?m)^Status: (.*)$`) captures the trailing `\r` (failing `ValidStatus("open\r")`) and `Topic()` splits on `"\n"` without trimming `"\r"` (failing `ValidTopic("branch\r")`), breaking `check`, `list`, `run`, `merge`, `comment`, and `close` on CRLF task files.

## Steps

1. Validate `utf8.ValidString(body)` in `withTaskStore` (`internal/cli/command_store.go:58-79`) before acquiring locks or committing, returning a clear error when `--body` or `--body-file` contains invalid UTF-8.
2. Update `statusLine`, `Status()`, `WithStatus()`, and `Topic()` in `internal/store/task.go` to handle an optional trailing `\r` (preserving CRLF line endings when `WithStatus` rewrites the status line, and trimming trailing `\r` when parsing `Status` and `Topic`).
3. Add regression tests for non-UTF-8 `--body`/`--body-file` rejection across `create`, `comment`, and `close`, and for CRLF task files in `store` (`Status`, `WithStatus`, `Topic`, `Scan`) and CLI workflows.
4. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
