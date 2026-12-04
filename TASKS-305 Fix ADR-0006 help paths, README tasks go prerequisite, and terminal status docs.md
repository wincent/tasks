# TASKS-305: Fix ADR-0006 help paths, README tasks go prerequisite, and terminal status docs

Status: active

## Description

Fix the 4 documentation issues identified in the documentation audit (`TASKS-288`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`.

## Problem

1. **ADR-0006 file-path drift (`docs/adrs/0006-periodic-technical-debt-sweeps.md:24, 38, 74, 92, 99`)**: Five references point to `internal/cli/commands.go` for in-app `--help` text, whereas `internal/cli/commands.go` contains only registry plumbing and actual per-command `--help` strings live in `internal/cli/command_*.go` and `internal/cli/merge.go` (alongside `internal/cli/help.go`).
2. **Missing `--background` qualification in `docs/usage/configuration.md:27, 40`**: The `### Terminal status` section states that `tasks run` and `tasks go` (not `tasks pi`) and `tasks status --watch` emit OSC 7501 sequences whenever stdout is a terminal, `TMUX` is nonempty, and `TERM` is not `dumb`, omitting that `--background` runs never emit OSC 7501 (`internal/cli/launch.go:85-98`, `internal/cli/detached.go:373-387`, `internal/cli/background_test.go:177-218`).
3. **Omitted `tasks go` prerequisite in `README.md:46`**: Prerequisites states Pi is needed `for tasks run and tasks pi`, omitting `tasks go` (`internal/cli/command_go.go:60-90`, `internal/cli/launch.go:157-159`; cf. `docs/usage/model-aliases.md:3, 21`).
4. **Accreted repetition in `docs/usage/configuration.md:27, 36-40`**: `### Terminal status` repeats the command list and terminal-gating condition verbatim between lines 27 and 40, re-lists the boolean values between lines 36 and 38, and restates both override directions in line 39.

## Fix Approach

- In `docs/adrs/0006-periodic-technical-debt-sweeps.md` (lines 24, 38, 74, 92, 99), replace `internal/cli/commands.go` with `internal/cli/command_*.go` and `internal/cli/merge.go` where referencing in-app `--help` text.
- In `docs/usage/configuration.md` (`### Terminal status`, lines 27, 36-40), qualify `tasks run` and `tasks go` as foreground runs (excluding `--background` and `tasks pi`) and tighten the bullets so command/terminal gating, accepted boolean values, and precedence are each stated once concisely.
- In `README.md:46`, update `for \`tasks run\` and \`tasks pi\`` to `for \`tasks run\`, \`tasks pi\`, and \`tasks go\``.
- Keep Markdown single-line (no hard-wrapping) and ASCII quotes/apostrophes only.

## Verification

- `bin/check-format`
- `go test -count=1 ./internal/cli -run TestHelp`
