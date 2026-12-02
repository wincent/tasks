# TASKS-213: Add ASCII fast path to terminal.Plain and avoid redundant singleLine scans in tail.ActivityTracker

Status: merged

## Description

`terminal.Plain` (`internal/terminal/plain.go:11-74`) is called on every rendered field at up to 10 Hz in `tasks status --watch` (`watchFastStep = 100ms`), multiple times per row in interactive `tasks list`/`tasks search`, and on every JSONL entry parsed by `tail.ActivityTracker.Poll`. It currently always allocates a zero-capacity `strings.Builder` and copies rune-by-rune even for pure printable ASCII strings.

In `internal/tail/activity.go:248-255,383-395`, `singleLine` runs `terminal.Plain` over entire multi-KB assistant message blocks before `strings.Cut(plain, "\n")` extracts only the first non-empty line, and `(*ActivityTracker).set` (`activity.go:249`) calls `singleLine(description)` a second time even though all callers (`activity.go:528-692`) already pass `singleLine`-normalized strings.

## Fix Approach

- In `terminal.Plain` (`internal/terminal/plain.go:11-74`), add a zero-allocation byte-scan fast path that returns `text` unchanged when every byte is printable ASCII (`0x20 <= b && b < 0x7f`), `\n`, or `\t`; on the slow path, call `out.Grow(len(text))` up front.
- In `internal/tail/activity.go`, fast-path `singleLine` to extract the first non-empty line before calling `terminal.Plain` when no ESC (`0x1b`) or C1 control/non-ASCII lead byte precedes the newline, and eliminate the duplicate `singleLine` call in `(*ActivityTracker).set` (keeping normalization at a single clear boundary).
- Add unit tests in `internal/terminal/` and `internal/tail/activity_test.go` verifying identical output for pure ASCII, UTF-8, ANSI/OSC/C1 control sequences, and multiline messages with escape sequences spanning lines.

## Verification

- Run `go test -race ./internal/terminal ./internal/tail`.
- Run `bin/vet` and `bin/check-format`.
