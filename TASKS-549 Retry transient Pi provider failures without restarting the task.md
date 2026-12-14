# TASKS-549: Retry transient Pi provider failures without restarting the task

Status: open

## Description

## Problem

From Dec 8-13, 2026, Pi logged nine assistant turns with `stopReason: "error"` and `errorMessage` equal to `{"error":"Bad Gateway"}` on `datadog-google/gemini-4-neon`. Six were task runs (403, 515, 530, 534, 536, and 538). Each completed after the identical task prompt was resubmitted in the same session; TASKS-403 recovered when resubmitted 38 seconds later. The other five were retried much later, so their earliest recovery times are unknown. Separately, a parent session re-dispatched a failed read-only audit subagent after 20 seconds, and the replacement completed without human input.

## Desired behavior

- Retry the failed model call in the existing Pi session with bounded backoff and jitter. Preserve the task's worktree and completed tool results; never automatically replay a tool call or restart the task from scratch. Honor cancellation during backoff. Report retries and retain an actionable failure reason if the retry budget is exhausted.
- Prefer classification at the Pi/provider boundary using structured HTTP status, transport error codes, and `Retry-After`. Allow known transient failures such as HTTP 502/503/504, request timeouts, connection resets, and temporary rate limits. Honor `Retry-After` within the retry budget. Do not retry authentication or permission failures, invalid requests or oversized context, exhausted quota, user cancellation, tool failures, or unclassified errors.
- The launcher currently sees a free-form `errorMessage` in the assistant `message_end` event (see `src/cli/workflow/launch.rs`). Check whether Pi can handle the retry directly or expose structured failure metadata. If a `tasks`-side fallback is needed, recognize the exact JSON `{"error":"Bad Gateway"}` payload on an assistant error event, not arbitrary output or a nonzero process exit. Only retry if the same session can be resumed safely; otherwise report the error.
- Add deterministic coverage for transient failure followed by success, budget exhaustion, and representative non-retryable failures and cancellation. Verify that recovery does not replay completed tools or lose task progress.
