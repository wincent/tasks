# TASKS-288: Audit findings: documentation

Status: closed

## Description

Read-only documentation audit of the entire repository at `HEAD` `cd8289f83615625f7686e4544b899a4c3dd72e8f`, covering user-facing Markdown (`README.md`, `docs/usage/`), contributor/agent Markdown (`CONTRIBUTING.md`, `AGENTS.md`), in-app `--help` text (`internal/cli/help.go`, `internal/cli/commands.go`, `internal/cli/command_*.go`, `internal/cli/merge.go`), and factual drift in `docs/adrs/`.

## Verdict

Documentation and in-app `--help` text are generally accurate, consistent, and concise (no hard-wrapped Markdown, no broken links, exact 25-command parity between `README.md` and `commands.visible()`, all `spec.options` covered in `usage` and `details`, `go test ./internal/cli -run TestHelp` and `bin/check-format` pass). Found 4 small concrete issues: 1 ADR file-path drift, 2 minor factual omissions in user docs, and 1 localized repetition issue in `docs/usage/configuration.md`. Zero missing user/contributor contracts.

## Findings

### ADR Factual Drift

1. **Stale file path `internal/cli/commands.go` for in-app `--help` text** (`docs/adrs/0006-periodic-technical-debt-sweeps.md:24, 38, 74, 92, 99`)
   - **Rationale**: Five references in ADR-0006 point to `internal/cli/help.go` and `internal/cli/commands.go` for in-app `--help` text. Currently `internal/cli/commands.go` defines only `commandSpec`, `commandRegistry`, `register`, `visible`, and `unknownCommand` with zero help strings; per-command `--help` text lives in `internal/cli/command_*.go` and `internal/cli/merge.go` (alongside `internal/cli/help.go`).
   - **Recommended fix**: Replace `internal/cli/commands.go` with `internal/cli/command_*.go` and `internal/cli/merge.go` across lines 24, 38, 74, 92, and 99 of `docs/adrs/0006-periodic-technical-debt-sweeps.md`.

### Factual Drift

2. **Terminal status docs omit that `--background` runs do not emit OSC 7501** (`docs/usage/configuration.md:27, 40`)
   - **Rationale**: Lines 27 and 40 state that `tasks run` and `tasks go` (not `tasks pi`) and `tasks status --watch` emit OSC 7501 sequences whenever stdout is a terminal, `TMUX` is nonempty, and `TERM` is not `dumb`. In `internal/cli/launch.go:85-98` (`launchTaskWithOptions`) and `internal/cli/detached.go:373-387` (`startWorkerNative`, tested in `internal/cli/background_test.go:177-218`), `--background` runs detach immediately without creating a `terminal.ProgramStatus` emitter on the launcher's TTY and redirect worker stdout to `/dev/null`. Only foreground `tasks run` (including foreground `tasks run --parallel`), foreground `tasks go`, and `tasks status --watch` (`tasks st --watch`) emit OSC 7501.
   - **Recommended fix**: Qualify `tasks run` and `tasks go` in `docs/usage/configuration.md` as foreground runs (excluding `--background` and `tasks pi`).

3. **Prerequisites omits `tasks go` from commands requiring `pi`** (`README.md:46`)
   - **Rationale**: Line 46 says `Git for repository setup, and Pi (pi on your PATH) for tasks run and tasks pi.`, omitting `tasks go`, which also launches Pi and requires `pi` on `PATH` (`internal/cli/command_go.go:60-90`, `internal/cli/launch.go:157-159`; cf. `docs/usage/model-aliases.md:3, 21`).
   - **Recommended fix**: Update `README.md:46` to `for \`tasks run\`, \`tasks pi\`, and \`tasks go\``.

### Style & Formatting Drift

4. **Accreted repetition in `### Terminal status`** (`docs/usage/configuration.md:27, 36-40`)
   - **Rationale**: Line 40 repeats the command list and exact terminal-gating condition already stated on line 27; line 38 re-lists the boolean values (`true`/`1`/`on` and `false`/`0`/`off`) already listed on line 36; and line 39 states the `TASKS_TERMINAL_STATUS` precedence chain and then restates both override directions in parenthetical examples.
   - **Recommended fix**: Tighten `### Terminal status` alongside the `--background` fix above: state the command/terminal gating once (with a brief note that enabling the setting does not bypass terminal gating), reference the accepted boolean values without re-listing them, and state the precedence rule in one concise sentence.

## Scope Inspected

Verified all 18 in-scope Markdown files (`README.md`, `docs/usage/*.md`, `CONTRIBUTING.md`, `AGENTS.md`, `docs/adrs/0001-*.md`..`0012-*.md`), all 25 visible commands in `internal/cli/help.go`, `internal/cli/commands.go`, `internal/cli/command_*.go`, and `internal/cli/merge.go`, all 16 `bin/` scripts, and `.github/workflows/`.

## Closed (2026-12-04T13:01:05Z)

Reviewed and split all 4 approved findings into one focused documentation task:

- `TASKS-305`: Fix ADR-0006 help paths, README tasks go prerequisite, and terminal status docs (Findings 1, 2, 3, and 4)

No findings rejected or deferred.
