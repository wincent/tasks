# TASKS-279: Emit OSC 7501 program status from `tasks status --watch`

Status: active

## Description

When running tasks with `--background` (and optionally `--parallel`), detached workers run with `/dev/null` standard streams and intentionally do not emit OSC 7501 terminal program status sequences (`internal/terminal/program_status.go`). As a result, terminals such as kitty lose their tab-bar progress indicator for background runs.

Teach `tasks status --watch` to emit OSC 7501 program status updates while watching, so keeping a watcher open in a split or background tmux window (with `allow-passthrough all`) restores live kitty tab indicators for all background and parallel runs without detached workers ever touching a shared PTY.

### Protocol and ID design

- Reuse the existing single flat ID format (`id=tasks/<32-hex>`, `app=tasks`) wrapped in tmux DCS passthrough via `internal/terminal/program_status.go`.
- Do **not** use per-task hierarchical IDs (`tasks/<token>/<N>`): in kitty's OSC 7501 urgency ordering (`idle < working < done < error < blocked`), `done` outranks `working`, so emitting `done` for one finished parallel task while another is still `working` would prematurely replace the spinner with a checkmark until focus changes. A single aggregate ID keeps `working` active across the whole busy period and coexists cleanly with other apps (such as Pi's OSC 7501 extension).
- Gate emission on the same terminal and configuration rules as `tasks run` and `tasks go`: `terminal.IsTerminal(streams.Out)`, nonempty `TMUX`, `TERM != "dumb"`, and `terminal.status` / `TASKS_TERMINAL_STATUS` (resolved via `config.Load` + `ResolveTerminalStatus` before entering alt-screen, failing fast on invalid config or env values while leaving non-`--watch` `tasks status` unaffected).

### State transitions

Extend `terminal.ProgramStatus` (or add clean watch-oriented transition helpers) while keeping `tasks run` and `tasks go` behavior unchanged:

- **Idle at startup:** If `tasks status --watch` starts with no active runs and no active merge, emit nothing (do not emit `done` or `error` for pre-existing idle or previously-blocked tasks).
- **Busy (`working`):** Whenever any task in the snapshot has `Status == "active"` or `snapshot.merging` is true, emit `working` and track the task numbers observed as active during the current busy period.
- **Busy -> idle transition (`done` / `error`):** When active work drops back to zero (no active runs and no active merge):
  - Emit `error` if any task observed as active during that busy period is now `blocked`, or if `snapshot.err != nil`.
  - Otherwise emit `done`.
- **Subsequent busy period:** If a new run or merge becomes active while `tasks status --watch` remains open, transition back to `working` using the same `id` (overwriting the previous `done`/`error` record in the terminal).
- **Teardown (`clear`):** When `tasks status --watch` exits (`Ctrl-C` / context cancellation / error), emit `clear` if any status was emitted during the session (ensuring `working` is never left stuck in kitty) and ensure the sequence is written cleanly alongside `watchLeave`.
- Deduplicate identical consecutive states so steady-state polls (every 250ms-1s) do not spam OSC 7501 sequences.

### Documentation and testing

- Update `docs/usage/configuration.md` ("Terminal status" section) to document that `tasks status --watch` also emits OSC 7501 status and respects `terminal.status` / `TASKS_TERMINAL_STATUS`.
- Add unit tests in `internal/terminal/program_status_test.go` covering repeated `working` -> `done`/`error` -> `working` -> `clear` cycles on a single ID.
- Add watcher tests in `internal/cli/command_status_watch_test.go` (using `testutil.AssertOSC7501States` / `testutil.ParseTmuxOSC7501`) covering:
  - idle startup emitting nothing (including with pre-existing blocked tasks),
  - `working` -> `done` when an active run or merge finishes cleanly,
  - `working` -> `error` when an active run transitions to `blocked` or polling errors,
  - multiple concurrent active runs staying in `working` until the last one finishes,
  - repeated busy cycles (`working` -> `done` -> `working` -> `error` -> `clear`),
  - `working` -> `clear` on `Ctrl-C` / context cancellation,
  - gating via `terminal.status` in `config.yml`, `TASKS_TERMINAL_STATUS`, and missing `TMUX`.

## Description

When running tasks with `--background` (and optionally `--parallel`), detached workers run with `/dev/null` standard streams and intentionally do not emit OSC 7501 terminal program status sequences (`internal/terminal/program_status.go`). As a result, terminals such as kitty lose their tab-bar progress indicator for background runs.

Teach `tasks status --watch` to emit OSC 7501 program status updates while watching, so keeping a watcher open in a split or background tmux window (with `allow-passthrough all`) restores live kitty tab indicators for all background and parallel runs without detached workers ever touching a shared PTY.

### Protocol and ID design

- Reuse the existing single flat ID format (`id=tasks/<32-hex>`, `app=tasks`) wrapped in tmux DCS passthrough via `internal/terminal/program_status.go`.
- Do **not** use per-task hierarchical IDs (`tasks/<token>/<N>`): in kitty's OSC 7501 urgency ordering (`idle < working < done < error < blocked`), `done` outranks `working`, so emitting `done` for one finished parallel task while another is still `working` would prematurely replace the spinner with a checkmark until focus changes. A single aggregate ID keeps `working` active across the whole busy period and coexists cleanly with other apps (such as Pi's OSC 7501 extension).
- Gate emission on the same terminal and configuration rules as `tasks run` and `tasks go`: `terminal.IsTerminal(streams.Out)`, nonempty `TMUX`, `TERM != "dumb"`, and `terminal.status` / `TASKS_TERMINAL_STATUS` (resolved via `config.Load` + `ResolveTerminalStatus` before entering alt-screen, failing fast on invalid config or env values while leaving non-`--watch` `tasks status` unaffected).

### State transitions

Extend `terminal.ProgramStatus` (or add clean watch-oriented transition helpers) while keeping `tasks run` and `tasks go` behavior unchanged:

- **Idle at startup:** If `tasks status --watch` starts with no active runs and no active merge, emit nothing (do not emit `done` or `error` for pre-existing idle or previously-blocked tasks).
- **Busy (`working`):** Whenever any task in the snapshot has `Status == "active"` or `snapshot.merging` is true, emit `working` and track the task numbers observed as active during the current busy period.
- **Busy -> idle transition (`done` / `error`):** When active work drops back to zero (no active runs and no active merge):
  - Emit `error` if any task observed as active during that busy period is now `blocked`, or if `snapshot.err != nil`.
  - Otherwise emit `done`.
- **Subsequent busy period:** If a new run or merge becomes active while `tasks status --watch` remains open, transition back to `working` using the same `id` (overwriting the previous `done`/`error` record in the terminal).
- **Teardown (`clear`):** When `tasks status --watch` exits (`Ctrl-C` / context cancellation / error), emit `clear` if any status was emitted during the session (ensuring `working` is never left stuck in kitty) and ensure the sequence is written cleanly alongside `watchLeave`.
- Deduplicate identical consecutive states so steady-state polls (every 250ms-1s) do not spam OSC 7501 sequences.

### Documentation and testing

- Update `docs/usage/configuration.md` ("Terminal status" section) to document that `tasks status --watch` also emits OSC 7501 status and respects `terminal.status` / `TASKS_TERMINAL_STATUS`.
- Add unit tests in `internal/terminal/program_status_test.go` covering repeated `working` -> `done`/`error` -> `working` -> `clear` cycles on a single ID.
- Add watcher tests in `internal/cli/command_status_watch_test.go` (using `testutil.AssertOSC7501States` / `testutil.ParseTmuxOSC7501`) covering:
  - idle startup emitting nothing (including with pre-existing blocked tasks),
  - `working` -> `done` when an active run or merge finishes cleanly,
  - `working` -> `error` when an active run transitions to `blocked` or polling errors,
  - multiple concurrent active runs staying in `working` until the last one finishes,
  - repeated busy cycles (`working` -> `done` -> `working` -> `error` -> `clear`),
  - `working` -> `clear` on `Ctrl-C` / context cancellation,
  - gating via `terminal.status` in `config.yml`, `TASKS_TERMINAL_STATUS`, and missing `TMUX`.
