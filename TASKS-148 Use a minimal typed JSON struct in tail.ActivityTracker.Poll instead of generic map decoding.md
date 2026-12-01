# TASKS-148: Use a minimal typed JSON struct in tail.ActivityTracker.Poll instead of generic map decoding

Status: merged

## Description

Split from TASKS-132 (Performance audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 4).

### Problem

`ActivityTracker.Poll` (`internal/tail/activity.go:75-160`, called by `sessionActivityCache.poll` at `internal/cli/status_watch.go:106-143` and `prepareSession` at `internal/cli/task_session.go:265-282`) reads saved Pi `.jsonl` transcripts from byte 0 to EOF and calls generic `decode(record)` (`internal/tail/follow.go:17-33`), which decodes every line into nested `map[string]any` / `[]any` trees (plus a second `Decode(&extra)`).

Long-running Pi sessions reach 10-50+ MB due to `toolResult.content`, `toolCall.arguments`, `thinking` blocks, `bashExecution.output`, and base64 image payloads. `ActivityTracker.Apply` ignores all of those fields, yet `decode` materializes them on every historical and appended line (including during 250ms `tasks status --watch` polls).

### Fix Approach

- Replace generic `decode(record)` in `ActivityTracker.Poll` (`internal/tail/activity.go`) with a minimal typed struct (matching the approach in `piProgress.event` at `internal/cli/progress.go:100-118`, using `json.RawMessage` only for dynamically typed fields such as `timestamp`, `content` items' `type`/`name`, `isError`, and `exitCode`) while preserving exact UTF-8 validation, trailing-garbage rejection, and all `Apply` semantics.
- Keep `ActivityTracker.Apply(map[string]any)` working (or convert only via a small internal adapter) if any external callers or tests depend on it.
- Add tests and a small benchmark in `internal/tail/activity_test.go` covering large `toolResult.content` / `toolCall.arguments` / `thinking` / `bashExecution.output` / base64 payloads and confirming identical activity transitions with sharply lower allocations.

### Verification

- `go test -race ./internal/tail ./internal/cli -run 'Test.*Activity|Test.*Watch|Test.*Session|Test.*Tail'`
