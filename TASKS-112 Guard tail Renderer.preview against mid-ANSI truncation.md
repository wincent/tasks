# TASKS-112: Guard tail Renderer.preview against mid-ANSI truncation

Status: active

## Description

Follow-up from the final review sweep of TASKS-85 through TASKS-107 (specifically TASKS-104).

In `internal/tail/render.go`, `Renderer.preview` (lines 76-100) previously called `Safe(value)` before truncating to 300 runes, stripping any ESC bytes. After TASKS-104 changed `preview` to accept `text string` and assume already-safe input, `Renderer.body` (`internal/tail/render.go:224`) passes `r.content(message["content"], false)` into `r.preview(content)` for successful `toolResult` messages. When `r.Color` is true and a `toolResult` contains structured `thinking` or `toolCall` blocks, `r.content` emits ANSI escape sequences via `r.heading`, so truncating at 300 runes can slice inside an escape sequence or drop its trailing `\x1b[0m` reset.

## Steps

1. Add a zero-overhead fast-path guard in `Renderer.preview` (`internal/tail/render.go`), such as `if strings.IndexByte(text, 0x1b) >= 0 { text = Safe(text) }`, before line/rune truncation so plain text blocks avoid rescanning while colored structured blocks cannot be sliced mid-escape.
2. Add a regression test in `internal/tail/tail_test.go` exercising `Renderer{Color: true}` on a long successful `toolResult` containing a `thinking` or `toolCall` block and confirming truncation leaves no broken or unclosed ANSI sequences.
3. Verify with `bin/test`, `bin/vet`, and `bin/check-format`.
