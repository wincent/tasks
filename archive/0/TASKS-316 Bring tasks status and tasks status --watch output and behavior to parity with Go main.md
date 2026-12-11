# TASKS-316: Bring tasks status and tasks status --watch output and behavior to parity with Go main

Status: merged
Topic: rust

## Description

Match Go main's tasks status and tasks status --watch implementation (internal/cli/status.go, internal/cli/status_watch.go, internal/cli/command_status.go) in src/cli/workflow.rs and src/cli/mod.rs:

1. **JSON schema and data model parity (tasks status --json):**
   - Match Go's taskActivity JSON schema (`number`, `title`, `status`, `pid`, `worktree`, `session`, `reason`) without abbreviating home paths to `~` in JSON output.
   - Persist and read full `TaskSessionRecord` metadata in `claim-<N>.json` (`pid`, `started_at`, `elapsed_ms`, `reason`, `summary`, `worktree`, `branch`, `session_id`, `session_file`), updating `started_at`/`pid` on run start and accumulating `elapsed_ms` on finish.
   - Probe locks (`merge.lock`, `task-<N>.lock`, `run-<N>.lock`) read-only without creating state files on read-only status calls.
   - Distinguish live running agents (held run lock / PID) vs blocked/active/done tasks needing attention, matching Go's `describeActivity` semantics.

2. **Human-readable `tasks status` formatting parity:**
   - Render multi-line styled blocks matching Go's layout (underlined task ID, colored status + `(elapsed, pid N)`, italic title ellipsized to terminal width, indented `  Checkout: ~/...`, `  Session: ~/...`, `  Last activity (<age>): <desc>`, and indented failure `Reason`), abbreviating `/Users/greg.hurrell` (and its canonical symlink target) to `~` for human output.
   - Print `A local merge operation is in progress.` (with icon/color when styled) when merging, and `No active runs, merges or blocked tasks.` when idle.

3. **`tasks status --watch` interactive TUI parity:**
   - Require interactive stdin + stdout and non-dumb `TERM`; support synchronized frame updates (`\x1b[?2026h\x1b[H...\x1b[K...\x1b[J\x1b[?2026l`) without flicker or artificial `tasks status (watching ...)` header line.
   - Track per-task cumulative elapsed duration (updating at adaptive intervals) and incremental `ActivityTracker` session activity age (`Last activity (5s ago): ...`), with clean Ctrl-C (SIGINT/SIGTERM) exit restoring terminal state.
   - Integrate OSC 7501 `watchProgramStatus` transitions (working while tasks/merge active, done/clear when idle, respecting `terminal.status` and `TASKS_TERMINAL_STATUS`).

4. **Tests:** Add tests covering `status --json` schema (unabbreviated paths, PID/session/reason fields), human-readable formatting with `~` abbreviation, and `status --watch` frame rendering, adaptive elapsed/activity formatting, and OSC 7501 transitions. Verify with bin/check-format, bin/vet, and bin/test.

## Comment (2026-12-06T14:32:29Z)

Note: in `tasks status --watch`, ellipsize both the task title and the `Last activity (<age>): <desc>` line to `terminal::columns_fd` (matching `renderWatchLines` in Go `main:internal/cli/status_watch.go`), and abbreviate the runtime `$HOME` directory (not a hardcoded path).

## Merged (2026-12-06T21:08:34Z)

Merged into `rust` at `1d64c2205090d8b8c827edfbe45a73da4bbddda1`.
