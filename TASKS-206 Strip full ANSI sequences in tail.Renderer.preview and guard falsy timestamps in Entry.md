# TASKS-206: Strip full ANSI sequences in tail.Renderer.preview and guard falsy timestamps in Entry

Status: merged

## Description

Two rendering defects exist in `internal/tail/render.go`:

1. In `(Renderer).preview` (`internal/tail/render.go:63-66`), when `r.Color` is true and a successful `toolResult` contains a `thinking` or `toolCall` content block, `r.content` embeds ANSI SGR escape sequences before passing the string to `r.preview` (line 186). `preview` checks for `0x1b` and calls `Safe(text)`, which strips only the bare ESC byte (`0x1b`) and leaves broken CSI fragments like `[2;35m[thinking][0m` in the output while miscounting omitted characters.
2. In `(Renderer).Entry` (`internal/tail/render.go:213-223`), if a non-`message` record (such as `model_change` or `compaction`) contains a falsy non-nil `"timestamp"` (such as `""` or `0`), line 219 checks `if timestamp != nil` instead of `if truth(timestamp)`, appending `" 0"` or an empty ANSI wrapper `\x1b[2m\x1b[0m` that `TrimRightFunc(..., unicode.IsSpace)` cannot strip.

## Fix Approach

- In `(Renderer).preview` (`internal/tail/render.go:63-66`), strip full ANSI escape sequences using `terminal.Plain(text)` instead of `Safe(text)` (or avoid embedding SGR codes when rendering `toolResult` previews) before truncating and counting omitted characters.
- In `(Renderer).Entry` (`internal/tail/render.go:219`), change `if timestamp != nil` to `if truth(timestamp)`.
- Add regression tests in `internal/tail/tail_test.go` covering colored `toolResult` previews containing `thinking`/`toolCall` blocks and non-message entries with `""` and `0` timestamps.

## Verification

- Run `go test -race ./internal/tail`.
- Run `bin/vet` and `bin/check-format`.
