# TASKS-122: Show cumulative execution time in `tasks status --watch`

Status: active

## Description

`tasks status --watch` currently shows `Last activity (<duration>): <description>`, which tells you how long since the latest event, but not how much total execution time a task has spent across its run(s).

## Requirements

### 1. Track cumulative execution time per task session

- Extend `taskSession` (`internal/cli/task_session.go`, persisted in `claim-<n>.json` and `checkout-<hash>.json`) with optional fields for accumulated execution time (e.g. `elapsed_ms`) and the active run start timestamp (e.g. `started_at` in RFC3339Nano UTC).
- In `prepareSession`, preserve accumulated execution time when resuming an existing session from `saved` or `checkout-<hash>.json`.
- In `runLaunchTask` (`internal/cli/launch.go`), record `started_at` right before `runner.Run` (persisted via `writeTaskSession`), and as soon as `runner.Run` returns (covering success, error, interrupt, `Needs attention`, and blocked paths), fold `max(0, now - started_at)` into the accumulated elapsed time and clear `started_at` before writing the updated session record.
- Handle hard crashes (`SIGKILL` / power loss) where `started_at` remains set after the run lock is released:
  - In `tasks status --watch`, if a task is not live (`!live`) and `started_at` is set, cap that crashed segment at the session's latest `activity.At` (clamped to `>= started_at`, or `0` if no activity timestamp is available) instead of letting it keep ticking indefinitely.
  - When resuming such a crashed claim in `runLaunchTask` / `prepareSession`, fold that crashed segment (using the saved session's latest activity timestamp when available, or `0`) into accumulated elapsed time before recording the new `started_at`.
- Clamp any negative wall-clock deltas (e.g. clock skew) to `0`.
- For legacy or in-flight claims that have neither accumulated elapsed time nor `started_at`, omit the cumulative duration rather than displaying `0s`.

### 2. Render cumulative execution time in `tasks status --watch`

- Display the cumulative execution time inline on the task header line next to the status, without adding extra vertical lines:

```text
EXAMPLE-1  active (4m12s)  First parallel task
  Checkout: /path/to/worktree
  Session: /path/to/session.jsonl
  Last activity (1.4s): Finished bash.
```

- While `active`, compute `elapsed + max(0, now - started_at)` and update it in whole seconds (never tenths).
- While `blocked`, display the frozen cumulative `elapsed` (e.g. `EXAMPLE-1  blocked (4m12s)  First parallel task`), contrasting with `Last activity` which continues showing time since the last event.
- Keep steady-state `watchStateCache` efficiency intact: rely on the cached `claim-<n>.json` reads with no extra disk I/O per tick.

### 3. Align `nextWatchWait` to the 1-second boundary

- Update `nextWatchWait` (`internal/cli/status_watch.go`) so active tasks displaying a ticking cumulative execution timer also schedule redraw wakeups on the 1-second boundary (`time.Second - (elapsed % time.Second)`), setting `pollOnWake = false` when waking solely for a timer redraw.
- Do not schedule 10Hz redraws for cumulative time, and do not schedule timer wakeups for frozen (`blocked`) cumulative durations.

### 4. Format durations >= 120s as compact `h`/`m`/`s`

- Update `formatActivityDuration` (`internal/cli/status_watch.go`) and share whole-second formatting with cumulative execution time:
  - `Last activity`:
    - `< 30s`: tenths of a second (`0.1s`, `1.4s`, `29.9s`), updating every 0.1s.
    - `30s <= d < 120s`: whole seconds (`30s`, `35s`, `115s`, `119s`), updating every 1s.
    - `>= 120s`: compact `h`/`m`/`s` without zero-padding (matching `d.Truncate(time.Second).String()`), e.g. `2m0s`, `2m10s`, `59m30s`, `1h5m15s`, updating every 1s.
  - Cumulative execution time:
    - Always whole seconds (never tenths): `< 120s` as `Xs` (`0s`, `35s`, `115s`), and `>= 120s` using the same compact `h`/`m`/`s` format (`2m0s`, `2m10s`, `59m30s`, `1h5m15s`).

### 5. Verification

- Add unit tests for duration formatting across boundaries (`0s`, `0.1s`, `29.9s`, `30s`, `35s`, `115s`, `119s`, `120s`, `130s`, `59m30s`, `1h5m15s`, negative durations).
- Add unit tests for `nextWatchWait` 1-second alignment for active cumulative timers (including when `!hasActivity` or activity age `>= 30s`) and ensuring blocked tasks do not trigger timer wakeups.
- Add unit/integration tests for persisting `started_at`, folding elapsed time on exit (success, blocked, interrupted), accumulating across resumed runs, capping crashed runs at `activity.At`, and omitting cumulative time for legacy claims.
- Update and add `tasks status --watch` rendering tests for active ticking and blocked frozen cumulative times.
