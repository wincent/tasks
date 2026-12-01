# TASKS-176: Return ctx.Err() when glow is cancelled in renderMarkdown instead of printing raw Markdown

Status: active

## Description

Split from TASKS-169 (Correctness bugs audit round 2 of `HEAD` `f28492b94c5299685c3a235d61279297cedba175`, Finding 4).

### Problem

In `renderMarkdown` (`internal/cli/render.go:17-41`, called from `tasks show` at `internal/cli/command_show.go:42`), when `glow` is executed via `exec.CommandContext(ctx, binary, "-")` (line 22) and `ctx` is cancelled (for example via SIGINT or SIGTERM), `command.Run()` returns an error and the `else` branch (lines 30-40) does not check `ctx.Err()`. Instead, it prints `"tasks: glow failed (...); showing raw Markdown"` to `streams.Err`, writes the full raw Markdown to `streams.Out`, and returns `nil`.

### Fix Approach

- Inside the `command.Run()` error branch in `renderMarkdown` (`internal/cli/render.go:30`), check `if ctx.Err() != nil { return ctx.Err() }` before logging the fallback notice or printing raw Markdown.
- Add a unit test in `internal/cli/render_process_test.go` verifying that cancelling `ctx` while a fake `glow` binary is running returns `context.Canceled` with no raw Markdown fallback output.

### Verification

- `go test -race ./internal/cli -run 'TestRenderMarkdown'`
