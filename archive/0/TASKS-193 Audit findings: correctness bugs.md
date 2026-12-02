# TASKS-193: Audit findings: correctness bugs

Status: closed

## Description

Read-only correctness audit of all non-test production code (`cmd/`, `internal/`, inline cgo/C helpers, and `bin/` scripts) at `HEAD` `5addfd8fbd20a665b9542a3c3b8a57617da80045`, cross-referenced against `docs/adrs/` and existing tests.

The codebase is generally solid, with strong invariants around Git transactions, config evaluation, sparse checkouts, and crash-safe state batches. The 6 verified non-performance, non-security correctness defects below are specific edge cases where state transitions, crash durability, concurrent error handling, or rendering diverge from intended behavior.

- High severity: 1
- Medium severity: 3
- Low severity: 2

## High Severity

### 1. Interactive `tasks pi` on a previously `merged` or `done` task silently marks it `closed` when exiting without new commits

- **Location**: `internal/cli/launch.go:293-303` (`runLaunchTask`)
- **Rationale**: Per ADR-0009, rerunning a previously merged task starts a fresh worktree at the current destination tip when the destination already contains the retained task tip (`source.Head.ID == base`). Before launching Pi, `runLaunchTask` reads `task.Status` (line 129, e.g. `"merged"` or `"done"`) and updates the task on `refs/heads/tasks` to `"active"` (line 214). If the user runs `tasks pi NUMBER` interactively and exits cleanly without creating new commits, `included` is `true` and `head.ID == source.Head.ID` is `true` (line 293). The guard on line 294 checks `if interactive && (task.Status == "open" || task.Status == "blocked" || task.Status == "active")` and evaluates to `false` for `"merged"` and `"done"`. Execution then falls through to lines 297-303 and calls `setResult(ctx, repo, prefix, defaultTarget, n, "closed", "Pi exited successfully without new implementation changes.")`. A previously merged task (or a `done` task whose branch was merged outside `tasks`) is silently downgraded to `Status: closed` with a misleading "closed without changes" run result.
- **Recommended fix**: Handle previously `"merged"` (and `"done"` / `"closed"`) tasks explicitly when `included && head.ID == source.Head.ID`. For interactive `tasks pi`, never fall through to auto-closing a `"merged"` or `"done"` task: either block any non-`"closed"` interactive launch that produces no new commits, or restore the prior `"merged"` status without appending a bogus "closed without changes" note.

## Medium Severity

### 2. `prepareSession` writes a new Pi session file without fsyncing the file or directory before `writeTaskSession` durably publishes `claim-N.json`

- **Location**: `internal/cli/task_session.go:314-320` (`prepareSession`), called from `internal/cli/launch.go:196` before `writeTaskSession` at `internal/cli/launch.go:223`
- **Rationale**: ADR-0010 requires durable local state files to flush their contents with `state.SyncFile`, install atomically, and sync their parent directory with `state.SyncDirectory` before publishing any state that depends on those files. In `prepareSession`, newly created `.jsonl` session files are opened with `os.OpenFile(..., O_WRONLY|O_CREATE|O_EXCL, 0600)`, written via `json.NewEncoder(f).Encode(...)`, and closed without calling `state.SyncFile` or `state.SyncDirectory`. Immediately afterward, `runLaunchTask` calls `writeTaskSession`, which uses `state.Batch` (`AtomicWrite` + `SyncDirectories`) to durably publish `claim-N.json` and `checkout-<hash>.json` pointing to `record.SessionFile`. On a crash or power loss before the OS flushes the `.jsonl` file's data blocks, `claim-N.json` durably references a 0-byte or truncated `.jsonl` file. On the next `tasks run` or `tasks pi`, `openSession` fails with `io.EOF` (not `os.ErrNotExist`), so `prepareSession` (line 285) does not recreate the session and permanently blocks launching the task with `open saved Pi session: EOF` until manual deletion.
- **Recommended fix**: Marshal the session header line into a buffer and install `record.SessionFile` via `state.Batch.AtomicCreate` followed by `batch.SyncDirectories()` (or call `state.SyncFile(f)` before closing and `state.SyncDirectory(path)` before returning from `prepareSession`).

### 3. `editTask` calls `os.Lstat(task.Path)` before checking `current.Path != task.Path`, breaking concurrent-rename conflict reporting

- **Location**: `internal/cli/editor.go:268-285` (`editTask`)
- **Rationale**: After the interactive editor exits, `editTask` reopens the store and calls `current, err := tasks.ReadWorking(n)` (line 268). If another process renamed task `N` (for example via `tasks edit N --title "..."`) while the editor was open, `ReadWorking(n)` succeeds and returns `current` with the new filename (`current.Path != task.Path`). However, lines 273-277 immediately execute `actual, err = os.Lstat(task.Path)` against the old filename before line 283 checks `if current.Path != task.Path || current.Content != task.Content || ...`. Because the old filename no longer exists, `os.Lstat` returns a raw `ENOENT` error (`lstat .../PREFIX-N Old.md: no such file or directory`), bypassing the intended user-facing message `"task changed while the editor was open; reconcile the draft and retry"` and leaving the `current.Path != task.Path` check unreachable for non-prospective stores unless a different file was recreated at the old path.
- **Recommended fix**: Check `if current.Path != task.Path || current.Content != task.Content` before calling `os.Lstat(task.Path)`, and treat `os.ErrNotExist` from `os.Lstat(task.Path)` as a concurrent-change conflict.

### 4. `parseTicketTopicPath` propagates `strconv.Atoi` overflow errors, causing `RecordedTopics()` and `tasks cleanup` to fail on out-of-range ticket-shaped filenames

- **Location**: `internal/store/topics.go:14-26` (`parseTicketTopicPath`), called by `CommittedTopics` (`topics.go:46`) and `WorkingTopics` (`topics.go:91, 108, 125`)
- **Rationale**: `parseTicketTopicPath` matches filenames across all prefixes with `ticketName` (`^([A-Z][A-Z0-9]*)-([1-9][0-9]*) (.+)\.md$`) and converts `match[2]` with `strconv.Atoi`, returning the error if conversion fails. By contrast, `parseTicketBase` (`internal/store/task.go:554`) treats an out-of-range number as a non-ticket (`ok = false`), and `observedNumbers` (`internal/store/number.go:154`) ignores out-of-range numbers on non-current prefixes. If any file in `refs/heads/tasks` (committed or untracked in the `tasks/` root or `archive/`) matches the pattern with digits exceeding `math.MaxInt` (such as a timestamped note `NOTE-2026040112345678901234 summary.md`), `RecordedTopics()` fails with `strconv.Atoi: ... value out of range`, causing `tasks cleanup` and post-merge checkout cleanup to fail destination verification and refuse to remove any branch or worktree.
- **Recommended fix**: When `strconv.Atoi` returns `strconv.ErrRange` in `parseTicketTopicPath`, treat the filename as not a ticket (`return "", false, nil`), matching `parseTicketBase`.

## Low Severity

### 5. `LockProbeCache.Held` (cache-miss path) and `probeLock` fail with `os.ErrNotExist` if a lock file is removed between `OpenFile` and `Lstat`

- **Location**: `internal/state/probe.go:74-80` (`probeLock`) and `internal/state/probe.go:186-189` (`(*LockProbeCache).Held`)
- **Rationale**: Both `probeLock` and `LockProbeCache.Held` treat an absent lock file at `OpenFile` as unlocked (`&Probe{}, nil` and `false, nil`), and `LockProbeCache.Held`'s cache-hit path explicitly handles `errors.Is(lstatErr, os.ErrNotExist)` after `os.Lstat` by deleting the cache entry and returning `(false, nil)` (lines 146-149). On the cache-miss path (line 186) and in `probeLock` (line 74), however, if a lock file is unlinked between `os.OpenFile` and `os.Lstat`, `os.ErrNotExist` is returned as a hard error. In `tasks status --watch` (`internal/cli/status_watch.go:315, 336`), this surfaces a spurious error banner in the TUI instead of reporting the lock as not held.
- **Recommended fix**: Handle `errors.Is(lstatErr, os.ErrNotExist)` after `os.Lstat` in both `probeLock` and the cache-miss branch of `LockProbeCache.Held` by closing the descriptor (after unlocking if `!held`) and returning `(&Probe{}, nil)` / `(false, nil)`.

### 6. `tail.Renderer.preview` corrupts embedded ANSI color codes via `Safe`, and `tail.Renderer.Entry` appends falsy non-nil timestamps on non-message records

- **Location**: `internal/tail/render.go:63-66` (`(Renderer).preview`) and `internal/tail/render.go:213-223` (`(Renderer).Entry`)
- **Rationale**: First, when `r.Color` is true and a successful `toolResult` contains a `thinking` or `toolCall` content block, `r.content` embeds ANSI SGR escape sequences (such as `\x1b[2;35m[thinking]\x1b[0m`) before passing the string to `r.preview` (line 186). `preview` checks for `0x1b` and calls `Safe(text)` (lines 64-65), which strips only the single ESC byte (`0x1b`) and leaves raw CSI fragments like `[2;35m[thinking][0m` in the output while miscounting omitted characters. Second, in `Entry` (lines 213-223), if a non-`message` session record (such as `model_change` or `compaction`) contains a falsy non-nil `"timestamp"` (for example `""` or `0`), `!truth(timestamp)` is true, the `entry["message"].(map[string]any)` assertion fails, and `timestamp` remains non-nil; line 219 (`if timestamp != nil`) then appends `" " + r.paint(timestamp, "2")`, rendering a spurious `" 0"` or trailing ANSI escape sequence `\x1b[2m\x1b[0m` that `TrimRightFunc(..., unicode.IsSpace)` cannot strip.
- **Recommended fix**: In `preview`, strip ANSI escape sequences with `terminal.Plain(text)` instead of `Safe(text)` (or render toolResult previews without SGR codes). In `Entry`, guard line 219 with `if truth(timestamp)` instead of `if timestamp != nil`.

## Audit Verification

- Audited revision: `5addfd8fbd20a665b9542a3c3b8a57617da80045` (clean working tree, read-only static audit).
- Cross-checked findings against `docs/adrs/0004`, `0007`, `0008`, `0009`, `0010`, `0012` and existing test suites.
- Automated tests (`go test ./...`) were not run as part of this static audit.

## Closed (2026-12-02T10:28:14Z)

Split all findings from this correctness audit into focused implementation tasks:

- `TASKS-195`: Preserve merged and done status when interactive tasks pi exits without new commits (finding #1)
- `TASKS-202`: Durably fsync newly created Pi session files before publishing claim-N.json (finding #2)
- `TASKS-203`: Check current.Path before os.Lstat in editTask on concurrent rename (finding #3)
- `TASKS-204`: Use parseTicketBase in parseTicketTopicPath to handle out-of-range numeric suffixes (finding #4, deduplicated with `TASKS-191` finding #4)
- `TASKS-205`: Treat concurrent lock unlink as unlocked in probeLock and LockProbeCache.Held (finding #5)
- `TASKS-206`: Strip full ANSI sequences in tail.Renderer.preview and guard falsy timestamps in Entry (finding #6)

No findings were rejected or deferred.
