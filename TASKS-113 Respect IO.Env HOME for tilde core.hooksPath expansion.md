# TASKS-113: Respect IO.Env HOME for tilde core.hooksPath expansion

Status: active

## Description

Follow-up from the final review sweep of TASKS-85 through TASKS-107 (specifically TASKS-86).

In `internal/cli/hooks.go` (lines 24-33), `core.hooksPath` tilde expansion switched from `streams.userHomeDir()` to `git.ConfigurationPath(directory)` so bare `~` works and `~user/...` is rejected instead of falling through to a relative worktree path. However, `git.ConfigurationPath` resolves `~` and `~/` using `library.home` captured once at `git_libgit2_init()` from the process environment (`internal/git/native.go:188-197`, `internal/git/config_environment.go:559-567`), ignoring any `HOME` override supplied in `streams.Env` (`IO.Env`). Real CLI executions (`cmd/tasks`) are unaffected because process `HOME` matches `IO.Env`, but in-process `cli.Run` callers and tests using `IO.Env` behave inconsistently with `internal/cli/config.go` and `internal/cli/task_session.go` (which both use `streams.userHomeDir()`).

## Steps

1. Update `hook` in `internal/cli/hooks.go` so that when `directory` is `"~"` or starts with `"~/"` and `streams.Env` overrides `HOME` (or via `streams.userHomeDir()` directly), `~` / `~/` expands against `streams.userHomeDir()` (preserving NUL validation and empty-result disabling), while still delegating `~user/...` and other paths to `git.ConfigurationPath` so `~user` continues to fail cleanly.
2. Add a test in `internal/cli/hooks_test.go` verifying that `hook` honors a custom `HOME` in `IO.Env` for both `core.hooksPath = ~` and `core.hooksPath = ~/...` without mutating process `HOME`, while continuing to reject `~someone/hooks`.
3. Verify with `bin/test`, `bin/vet`, and `bin/check-format`.
