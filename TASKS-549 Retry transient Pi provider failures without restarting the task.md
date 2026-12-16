# TASKS-549: Retry transient Pi provider failures without restarting the task

Status: open

## Description

### Problem

From Dec 8-13, 2026, Pi logged nine assistant turns with `stopReason: "error"` and `errorMessage` equal to `{"error":"Bad Gateway"}` on `datadog-google/gemini-4-neon`. Six were task runs (TASKS-403, TASKS-515, TASKS-530, TASKS-534, TASKS-536, and TASKS-538). All six completed and committed once resumed in the same session: TASKS-403 recovered when resumed 38 seconds later, and a separate read-only audit subagent succeeded when re-dispatched 20 seconds after the same error. The other five task runs were resumed 53 minutes to nearly 11 hours later after manual intervention.

### Research findings

- **Pi already has built-in auto-retry, and `Bad Gateway` fell through a narrow classification gap.** `@earendil-works/pi-coding-agent` runs `AgentSession._prepareRetry` by default (`maxRetries: 3`, `baseDelayMs: 2000`, `maxAgentDelayMs: 60000`, deterministic `2s, 4s, 8s` delays without jitter), omitting the failed assistant turn via `context_edit` and emitting `auto_retry_start` / `auto_retry_end` JSON events on stdout. `@earendil-works/pi-ai` also has an optional inner `retryProviderRequest` layer that handles `Retry-After` and `retry-after-ms`.
- **Why `{"error":"Bad Gateway"}` bypassed Pi's retry:** In `@earendil-works/pi-ai`, `formatProviderError` drops `norm.status` (`502`) whenever `error.message` already includes the response body (`messageCarriesBody: true`, which happens with `@google/genai`), leaving bare `{"error":"Bad Gateway"}`. `RETRYABLE_PROVIDER_ERROR_PATTERN` matches numeric `502` (as well as `terminated`, `fetch failed`, `other side closed`, `service unavailable`, and `server error`), but does not match `bad gateway` or `gateway timeout`.
- **Partial Pi retries before `Bad Gateway`:** In four of the nine sessions (TASKS-515, TASKS-534, TASKS-538, and one interactive session), the immediately preceding turn failed with `terminated: Response does not match the HTTP/1.1 protocol (Invalid EOF state)` or `fetch failed: other side closed (UND_ERR_SOCKET)`. Pi recognized that error, emitted `context_edit` and `auto_retry_start` (`attempt: 1, maxAttempts: 3`), and retried -- only for the retry to return `{"error":"Bad Gateway"}`, causing Pi to emit `auto_retry_end` (`success: false, attempt: 1`) and stop with unused retry budget.
- **Observed failure durations:** Only TASKS-403 failed fast (`durationMs = 1994`, ~2s). The three Dec 8 interactive `Bad Gateway` turns took `123.7s`, `130.9s`, and `164.8s` (2m03s-2m45s), and the other five task runs logged `8.5` to `53` minutes (`512s` to `3161s`, likely gateway hangs and/or host sleep). Because real `502` responses commonly take over two minutes, a tight 120-second wall-clock deadline from first failure would cut off retries 2+ on slow `502`s while never being reached on fast `502`s.
- **Layering and scope:** The ideal root fix is upstream in `@earendil-works/pi-ai` (matching `bad.?gateway` / `gateway.?timeout` and/or preserving HTTP status in `formatProviderError`, plus adding jitter to `retryDelayMs`). Because `tasks` cannot edit Pi and does not receive HTTP response headers over Pi's `--mode json` stream (`Retry-After` is not visible to `tasks`), this ticket scopes a lean `tasks`-side fallback in `src/cli/workflow/launch.rs` that safely catches unrecognized gateway errors without stacking a full retry loop on top of Pi's own retries once Pi is fixed.

### Desired behavior

- Scope automatic retries to non-interactive `tasks run` (`!interactive` in `src/cli/workflow/launch.rs`). Leave interactive `tasks launch` unchanged.
- Keep `task_lock` and `run_lock` held and the task status `active` across retry attempts; do not transition the task to `blocked` until retries are exhausted or a non-retryable failure occurs. Preserve the existing worktree and Pi session file (`--session <file>`).
- Retry **only** when Pi exits cleanly with status 0 (`GroupPipedOutcome::Exited(0)`) and the final assistant `message_end` event has `stopReason: "error"` with an `errorMessage` that parses as a narrow transient gateway payload: a JSON object whose `"error"` string is `"Bad Gateway"` or `"Gateway Timeout"` (trimmed, case-insensitive). Do **not** retry non-zero exit codes, `GroupStillRunning`, signal interruptions, spawn/wait errors, `stopReason: "aborted"` or `"length"`, `needs_attention` summaries, tool errors, or unclassified `errorMessage` values.
- Avoid stacking retries on top of Pi's built-in retries: extend `PiJsonProgress` in `src/cli/workflow/launch.rs` to track Pi's `auto_retry_start` (`attempt`, `maxAttempts`) and `auto_retry_end` (`success`, `attempt`) events, resetting that tracking whenever a subsequent assistant `message_end` succeeds (non-error). Skip `tasks`-level retry if Pi already exhausted its own retry budget on the failing turn (`auto_retry_end` with `success: false` and `attempt >= maxAttempts` where `maxAttempts > 0`). Allow `tasks`-level retry if Pi did not retry (`attempt == 0`) or stopped early (`attempt < maxAttempts`, as when a recognized socket error is followed by an unrecognized `Bad Gateway`).
- Resume in the same Pi session by re-invoking Pi with `--session <session_file> --mode json` (preserving `--model` and environment variables) and a short continuation prompt (for example, `"The previous model request failed with a transient gateway error. Continue from where you left off without repeating completed work."`) rather than re-sending the full task prompt.
- Honor `SIGINT`/`SIGTERM` cancellation during the backoff wait, recording the interrupted state and returning `WorkflowError::Interrupted(sig)` consistently with an interruption while Pi is running.
- Emit a concise progress line to `out` before each backoff wait (attempt number, retry limit, delay, and reason) so foreground output and detached run logs explain the pause. If retries are exhausted, record the task as `blocked` with an actionable reason preserving the final provider error and noting that retries were exhausted.

### Retry schedule

- Allow at most **3 consecutive retries** after an initial failed run, and at most **5 total retries** across a single `tasks run` invocation (resetting the consecutive counter only when a resumed run produces a non-error assistant turn or tool execution before failing again).
- Use exponential backoff with equal jitter and delay ceilings of **8, 16, and 32 seconds**, sampling each wait uniformly from half its ceiling to the ceiling (**4-8s**, **8-16s**, and **16-32s**), measured from the exit of the preceding failed run. Starting at 4-8s avoids burning attempts in the first few seconds of a gateway rollover while spanning ~28-56 seconds of cumulative backoff wait (expected ~42s).
- Do not impose a tight 120-second wall-clock deadline from first failure, because observed `Bad Gateway` calls often take over two minutes before returning. Bound worst-case retry impact via the small attempt limits above (never interrupting an in-flight call).

### Testing

- Add unit tests in `src/cli/workflow/launch.rs` with deterministic randomness and a testable sleep hook covering: equal-jitter delay ranges (`4-8s`, `8-16s`, `16-32s`), strict gateway error classification (accepts exact `{"error":"Bad Gateway"}` / `{"error":"Gateway Timeout"}`, rejects arbitrary strings, non-JSON, auth/quota/context errors, `aborted`, and `length`), and `PiJsonProgress` tracking of `auto_retry_start`/`auto_retry_end` (retries on `attempt == 0` and `attempt < maxAttempts`, skips on `attempt >= maxAttempts`, resets after a successful turn).
- Add integration tests (under `tests/integration/launch_lifecycle.rs` or `tests/integration/pi_launcher_workflows.rs`, with zero/minimal test backoff overrides or hook) verifying:
  - Transient `Bad Gateway` followed by a successful resumed run using the same `--session` file and continuation prompt, without marking the task `blocked` in between or re-sending the initial task prompt.
  - Consecutive retry budget exhaustion marking the task `blocked` with the final error and retry-exhausted context.
  - No `tasks`-level retry when Pi reports `auto_retry_end` with `success: false` and `attempt >= maxAttempts`.
  - No retry on non-zero exit status or non-retryable `errorMessage`.
  - Clean `SIGINT`/`SIGTERM` cancellation during the backoff wait.

## Comment (2026-12-16T10:10:27Z)

### Upstream Pi tracker check (2026-12-16)

Holding off on making any `tasks`-side changes here until the upstream dust settles on `earendil-works/pi`.

Relevant upstream issues and PRs on `earendil-works/pi` (all three gaps from the description -- missing `bad.?gateway` / `gateway.?timeout` patterns, `formatProviderError` dropping `norm.status` when `messageCarriesBody: true`, and lack of jitter in `retryDelayMs` -- remain present on upstream `main` as of 2026-12-16):

- **Root-cause issue (open)**: [earendil-works/pi#11071](https://github.com/earendil-works/pi/issues/11071) (*ai: preserve structured provider failure metadata through AssistantMessage*) -- tracks preserving structured HTTP status / error metadata on `AssistantMessage`, including the `@google/genai` dropped-status case.
- **Exact `Bad Gateway` gap (auto-closed, never fixed)**: [earendil-works/pi#9712](https://github.com/earendil-works/pi/issues/9712) (*Retry plain "Bad Gateway" errors*) -- auto-closed by `github-actions[bot]` without reopening; no PR was opened.
- **JSON mode exit code change (open issue + open PR)**: [earendil-works/pi#12208](https://github.com/earendil-works/pi/issues/12208) (*JSON mode exits successfully even after an agent error*) and [earendil-works/pi#12356](https://github.com/earendil-works/pi/pull/12356) (*fix(coding-agent): exit nonzero in JSON mode when the final response fails*). **Important caveat if we do implement this task later**: once `#12208` / `#12356` lands, `pi --mode json` will exit `1` instead of `0` on final `stopReason: "error"`, so the retry gate in the description (`GroupPipedOutcome::Exited(0)` only) would need to be relaxed to `Exited(0 | 1)` when the parsed JSONL stream confirms a matching final `message_end` transient gateway error.
- **Related closed/untriaged items**: [earendil-works/pi#11840](https://github.com/earendil-works/pi/pull/11840) (auto-closed PR adding jitter to agent retries), [earendil-works/pi#13219](https://github.com/earendil-works/pi/issues/13219), [earendil-works/pi#13156](https://github.com/earendil-works/pi/issues/13156), [earendil-works/pi#13147](https://github.com/earendil-works/pi/issues/13147), and [earendil-works/pi#12344](https://github.com/earendil-works/pi/issues/12344).
