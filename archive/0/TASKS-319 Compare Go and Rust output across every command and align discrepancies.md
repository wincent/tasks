# TASKS-319: Compare Go and Rust output across every command and align discrepancies

Status: merged
Topic: rust

## Description

Systematically compare the exact output (stdout, stderr, exit codes, `--json`, `--raw`, and interactive TTY/PTY ANSI styling) of every `tasks` subcommand between the Go baseline (`main` / `go/tasks-go`) and the Rust binary on the `rust` branch, after the other parity tasks (TASKS-307..TASKS-318) have landed.

## Commands to compare (piped + TTY/PTY)

- Bare `tasks` (recent tasks + help)
- `help` / `--help` / `<cmd> --help` and typo suggestions
- `version` / `--version`
- `config`
- `init`
- `list` (default, status filters, `all`, `--include-archived`, `--query`, `--verbose`, `--json`, empty state)
- `search` (matches, no matches, `--status`, `--include-archived`, `--query`, `--verbose`, `--json`)
- `show` (default latest, numbered, archived, `--raw`, TTY `glow` vs fallback)
- `create`, `edit`, `comment`, `close`, `archive`, `unarchive`, `store` (TTY confirmation vs piped paths, error diagnostics)
- `check` (clean vs malformed tickets)
- `status` / `st` (idle, running, blocked, merging, `--json`, `--watch` frames)
- `worktree`, `sh`, `tail`
- `run`, `pi`, `go`, `merge`, `cleanup` (preview + `--apply`, conflicts, failure diagnostics)

## Handling intentional deviations

- Do not blindly revert improvements where Rust does a better job; distinguish unintended regressions from intentional improvements and preserve approved deviations (for example, keeping `open` rendered in green in `tasks list` rather than Go's uncolored white).
- Document any remaining intentional differences clearly in the task summary for maintainer review, and align all unintended discrepancies with regression tests.

Verify with `bin/check-format`, `bin/vet`, and `bin/test`.

## Merged (2026-12-07T08:25:20Z)

Merged into `rust` at `ed65387d9b6f2151b1cbd647bea6a5082ab08179`.
