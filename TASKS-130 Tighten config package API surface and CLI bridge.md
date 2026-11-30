# TASKS-130: Tighten config package API surface and CLI bridge

Status: active

## Description

Follow-up to commit `5091714`, which extracted user configuration loading, parsing, formatting, and resolution from `internal/cli` into `internal/config`.

## Requirements

- Unexport `config.Path` in `internal/config/config.go` since `Load` is its only caller (or add direct unit tests if there is a concrete reason to keep it exported).
- In `internal/cli/config.go`, update `loadUserConfig` so it avoids calling `streams.userHomeDir()` when `XDG_CONFIG_HOME` is already a nonempty absolute path.
- Review `Config.ResolveTerminalStatus(envOverride string)` in `internal/config/config.go`, which takes a generic `envOverride` string while hardcoding `TASKS_TERMINAL_STATUS:` in its error message: either move the `TASKS_TERMINAL_STATUS:` prefix into the `internal/cli` bridge while preserving the exact CLI error wording, or keep it intentionally in `internal/config` if preferred.

## Verification

- Run `go test -race ./internal/config ./internal/cli`, `bin/vet`, and `bin/check-format`.
